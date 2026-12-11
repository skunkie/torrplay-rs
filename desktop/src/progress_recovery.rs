// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Revision-guarded progress for the desktop player and recovery of final saves.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::{Client, Method, RequestBuilder, Url};
use serde::{Deserialize, Serialize};
use torrplay_api::{FileProgressSnapshot, Progress, ProgressCheckpointRequest, ProgressUpdate};

mod journal;

pub(crate) use journal::JournalVersion;
use journal::{Journal, JournalStore};

pub(crate) fn journal_warning(required: u32, remote: Option<&Url>, locale: Option<&str>) -> String {
    let file = if remote.is_some() {
        "progress.json"
    } else {
        "player-progress.json"
    };
    let mut message = if locale.is_some_and(|locale| locale.starts_with("ru")) {
        format!(
            "Для {file} нужна версия формата {required}. Закройте TorrPlay и переименуйте или удалите файл. Несинхронизированные позиции просмотра могут быть потеряны."
        )
    } else {
        format!(
            "TorrPlay requires format version {required} for {file}. Quit TorrPlay and rename or delete the file. Unsynced playback positions may be lost."
        )
    };
    if let Some(origin) = remote {
        message.push_str("\n\n");
        message.push_str(&JournalStore::remote_path(origin).to_string_lossy());
    }
    message
}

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
    /// can still commit even if the identity changes.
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
    pub(crate) number: u64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PendingSave {
    key: ProgressKey,
    torrent_id: String,
    base_revision: String,
    sample: ProgressUpdate,
}

impl PendingSave {
    fn checkpoint(&self) -> Result<ProgressCheckpointRequest> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|error| {
            anyhow::anyhow!("cannot generate a progress checkpoint ID: {error}")
        })?;
        Ok(ProgressCheckpointRequest {
            expected_revision: self.base_revision.clone(),
            checkpoint_id: random.iter().map(|byte| format!("{byte:02x}")).collect(),
            progress: self.sample.clone(),
            after: None,
        })
    }
}

enum CheckpointResult {
    Saved(Box<Progress>, String),
    Stale,
}

/// A journal entry can settle even when the watch must stay suspended.
#[must_use = "check the recovery result and whether the journal entry settled"]
pub(crate) struct RecoveryOutcome {
    pub result: Result<Option<Progress>>,
    pub settled: bool,
}

impl RecoveryOutcome {
    fn failed(error: anyhow::Error) -> Self {
        Self {
            result: Err(error),
            settled: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Retention {
    NotRetained,
    OlderSample,
    CurrentSample,
}

#[must_use = "check the save result and which sample was retained"]
pub(crate) struct SaveOutcome {
    pub result: Result<Progress>,
    pub retention: Retention,
}

struct Reconciled {
    snapshot: FileProgressSnapshot,
    cleanup: Option<Journal>,
    advanced: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecoveryMode {
    Watch,
    FinalSave,
    Background,
}

pub(crate) struct ProgressRetry {
    pub key: ProgressKey,
    pub torrent_id: String,
    pub marks_viewed: bool,
}

pub(crate) fn marks_viewed(sample: &ProgressUpdate) -> bool {
    (sample.position_seconds * 1000.0).round() * 10.0
        >= (sample.duration_seconds * 1000.0).round() * 9.0
}

struct ActiveCheckpoint {
    key: ProgressKey,
    snapshot: FileProgressSnapshot,
    awaiting_final: bool,
}

impl ActiveCheckpoint {
    fn confirmed(key: &ProgressKey, snapshot: FileProgressSnapshot) -> Self {
        Self {
            key: key.clone(),
            snapshot,
            awaiting_final: false,
        }
    }
}

/// All operations run through one owner so a recovery can neither clear nor
/// overwrite another task's pending save. The credential is kept in memory.
pub(crate) struct ProgressRecovery {
    origin: Url,
    client: Client,
    journal: JournalStore,
    retry_offset: usize,
    // A drained journal says nothing about a final sample it never received.
    unretained_profiles: VecDeque<String>,
    active: Option<ActiveCheckpoint>,
    remote: Option<RemoteProgress>,
    suspended: HashMap<ProgressKey, SavingSuspension>,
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
enum SavingSuspension {
    Unconfirmed,
    ConflictReported,
    RecoveredAfterResume,
}

/// Only the watch is provisional. Settled journal entries stay settled
/// even if media preparation or command dispatch is canceled.
#[must_use = "commit the handoff only after the player load command is sent"]
pub(crate) struct EpisodeHandoff<'a> {
    recovery: &'a mut ProgressRecovery,
    incoming: &'a ProgressKey,
    previous_suspension: Option<SavingSuspension>,
    active: Option<ActiveCheckpoint>,
    committed: bool,
}

impl EpisodeHandoff<'_> {
    pub(crate) fn recovery(&self) -> &ProgressRecovery {
        self.recovery
    }

    pub(crate) fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for EpisodeHandoff<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        self.recovery.active = self.active.take();
        if let Some(reason) = self.previous_suspension {
            self.recovery
                .suspended
                .insert(self.incoming.clone(), reason);
        } else {
            self.recovery.suspended.remove(self.incoming);
        }
    }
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
    pub(crate) fn journal_version(&self) -> JournalVersion {
        self.journal.version.clone()
    }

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
        Ok(Self {
            origin,
            client,
            journal: JournalStore::local(data_dir),
            retry_offset: 0,
            unretained_profiles: VecDeque::new(),
            active: None,
            suspended: HashMap::new(),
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
        let journal = JournalStore::remote(directory, &origin).await;
        Self {
            origin,
            client,
            journal,
            retry_offset: 0,
            unretained_profiles: VecDeque::new(),
            active: None,
            suspended: HashMap::new(),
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
    pub(crate) fn bind_remote_authority(
        &mut self,
        approval: crate::remote::ApprovalLease,
        authorization: tokio::sync::watch::Receiver<tokio::time::Instant>,
    ) {
        if let Some(remote) = &mut self.remote {
            remote.preloads.bind_authority(approval, authorization);
        }
    }

    pub(crate) fn record_native_close(&mut self, profile: &str, unretained: bool) {
        self.unretained_profiles.retain(|id| id != profile);
        if unretained {
            // Bound warnings even if profiles are repeatedly removed and recreated.
            if self.unretained_profiles.len() == journal::MAX_PENDING {
                self.unretained_profiles.pop_front();
            }
            self.unretained_profiles.push_back(profile.to_owned());
        }
    }

    pub(crate) fn has_unretained_final(&self, profile: &str) -> bool {
        self.unretained_profiles.iter().any(|id| id == profile)
    }

    pub(crate) fn begin_local_playback(&mut self) {
        self.suspended.clear();
        self.active = None;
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

    pub(crate) fn suspended_built_in_writer(&self, profile_id: &str, document: u64) -> Option<u64> {
        let visit = self.built_in_visit?;
        let key = &self.active.as_ref()?.key;
        (visit.document == document && key.profile_id == profile_id && self.saving_suspended(key))
            .then_some(visit.number)
    }

    fn checkpoint_for(&self, key: &ProgressKey) -> Option<&ActiveCheckpoint> {
        self.active.as_ref().filter(|active| active.key == *key)
    }

    fn awaiting_final(&self, key: &ProgressKey) -> bool {
        self.checkpoint_for(key)
            .is_some_and(|active| active.awaiting_final)
    }

    // An unconfirmed save still needs a retry or a warning on switch and close.
    pub(crate) fn skip_final_save(&self, key: &ProgressKey) -> bool {
        self.conflict_reported(key) || self.recovered_after_resume(key)
    }

    pub(crate) fn saving_suspended(&self, key: &ProgressKey) -> bool {
        self.suspended.contains_key(key)
    }

    pub(crate) fn conflict_reported(&self, key: &ProgressKey) -> bool {
        self.suspended.get(key) == Some(&SavingSuspension::ConflictReported)
    }

    pub(crate) fn recovered_after_resume(&self, key: &ProgressKey) -> bool {
        self.suspended.get(key) == Some(&SavingSuspension::RecoveredAfterResume)
    }

    pub(crate) fn resume_unconfirmed(&self, key: &ProgressKey) -> bool {
        self.saving_suspended(key) || self.awaiting_final(key)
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
            let suspension = if reported {
                SavingSuspension::ConflictReported
            } else {
                SavingSuspension::Unconfirmed
            };
            self.suspended.insert(key.clone(), suspension);
        }
    }

    fn suspend_unconfirmed(&mut self, key: &ProgressKey) {
        self.suspended
            .insert(key.clone(), SavingSuspension::Unconfirmed);
    }

    async fn reconcile(
        &self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        admit: &impl Fn() -> Result<()>,
        mode: RecoveryMode,
    ) -> Result<Reconciled> {
        ensure!(
            !self.saving_suspended(key),
            "saving is suspended for this video"
        );
        let mut journal = self.journal.read().await?;
        admit()?;
        let pending = journal.pending.iter().position(|entry| entry.key == *key);
        ensure!(
            mode == RecoveryMode::Watch || pending.is_some(),
            "the unconfirmed final save was not retained"
        );
        #[cfg(any(
            feature = "service-player",
            all(feature = "engine", target_os = "macos")
        ))]
        if pending.is_some() && self.is_remote() {
            crate::remote::playback::validate_torrent_identity(self, key, torrent_id, credential)
                .await?;
        }
        let mut snapshot = self.snapshot(key, torrent_id, credential).await?;
        admit()?;
        let starting_revision = snapshot.revision.clone();
        let active = self.checkpoint_for(key);
        let mut advanced =
            active.is_some_and(|active| active.snapshot.revision != starting_revision);
        let awaiting = active.is_some_and(|active| active.awaiting_final);
        let had_pending = pending.is_some();
        if let Some(index) = pending {
            if snapshot.revision == journal.pending[index].base_revision {
                // A temporary registration can change IDs without changing the
                // revision. Local background retries need the new route even
                // if this request fails. Remote retries use the authorized ID.
                if !self.is_remote() && journal.pending[index].torrent_id != torrent_id {
                    journal.pending[index].torrent_id = torrent_id.to_owned();
                    self.journal.persist(&journal).await?;
                }
                match self
                    .submit(
                        key,
                        torrent_id,
                        credential,
                        &journal.pending[index].checkpoint()?,
                        admit,
                    )
                    .await?
                {
                    CheckpointResult::Saved(progress, revision) => {
                        snapshot.revision = revision;
                        snapshot.progress = Some(*progress);
                    }
                    CheckpointResult::Stale => {
                        advanced |= active.is_some();
                        snapshot = self.snapshot(key, torrent_id, credential).await?;
                    }
                }
            }
            admit()?;
        }
        let advanced = advanced || (awaiting && snapshot.revision != starting_revision);
        let cleanup = had_pending.then(|| {
            journal.remove(key);
            journal
        });
        Ok(Reconciled {
            snapshot,
            cleanup,
            advanced,
        })
    }

    async fn recover(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        may_submit: impl Fn() -> bool,
        mode: RecoveryMode,
    ) -> RecoveryOutcome {
        let admit = || {
            ensure!(may_submit(), "progress recovery was canceled");
            Ok(())
        };
        let Reconciled {
            snapshot,
            cleanup,
            advanced,
        } = match self
            .reconcile(key, torrent_id, credential, &admit, mode)
            .await
        {
            Ok(reconciled) => reconciled,
            Err(error) => return RecoveryOutcome::failed(error),
        };
        let progress = snapshot.progress.clone();
        let awaiting = self.awaiting_final(key);
        if mode != RecoveryMode::Background && !advanced {
            // Keep the acknowledged revision even if journal cleanup fails.
            self.active = Some(ActiveCheckpoint {
                key: key.clone(),
                snapshot,
                awaiting_final: awaiting,
            });
        }
        let settled = cleanup.is_some();
        if let Some(journal) = cleanup
            && let Err(error) = self.journal.persist(&journal).await
        {
            return RecoveryOutcome::failed(error);
        }
        let result = if advanced {
            if awaiting && settled {
                self.suspended
                    .insert(key.clone(), SavingSuspension::RecoveredAfterResume);
            } else {
                self.suspend_unconfirmed(key);
            }
            Err(anyhow::anyhow!(
                "the saved playback progress advanced while a save was unconfirmed"
            ))
        } else {
            if mode != RecoveryMode::Background
                && let Some(active) = &mut self.active
            {
                active.awaiting_final = false;
            }
            Ok(progress)
        };
        RecoveryOutcome { result, settled }
    }

    /// Read the committed position even when recovery cannot settle an older save.
    pub(crate) async fn resume(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        may_submit: impl Fn() -> bool,
    ) -> Result<Option<Progress>> {
        self.resume_with_recovery(key, torrent_id, credential, false, may_submit)
            .await
            .result
    }

    async fn resume_with_recovery(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        expects_final_save: bool,
        may_submit: impl Fn() -> bool,
    ) -> RecoveryOutcome {
        self.active = None;
        let mode = if expects_final_save {
            RecoveryMode::FinalSave
        } else {
            RecoveryMode::Watch
        };
        let mut outcome = self
            .recover(key, torrent_id, credential, &may_submit, mode)
            .await;
        if !may_submit() {
            outcome.result = Err(anyhow::anyhow!("playback preparation was canceled"));
        } else if outcome.result.is_err() {
            outcome.result = self
                .resume_snapshot(key, torrent_id, credential, expects_final_save, may_submit)
                .await;
        }
        outcome
    }

    async fn resume_snapshot(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        expects_final_save: bool,
        may_submit: impl Fn() -> bool,
    ) -> Result<Option<Progress>> {
        let snapshot = self.snapshot(key, torrent_id, credential).await;
        ensure!(may_submit(), "playback preparation was canceled");
        let snapshot = snapshot.inspect_err(|_| self.suspend_unconfirmed(key))?;
        if !self.saving_suspended(key) {
            let awaiting_final = !matches!(self.has_pending_final_save(key).await, Ok(false));
            if expects_final_save && !awaiting_final {
                self.suspend_unconfirmed(key);
            } else {
                self.active = Some(ActiveCheckpoint {
                    key: key.clone(),
                    snapshot: snapshot.clone(),
                    awaiting_final,
                });
            }
        }
        Ok(snapshot.progress)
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

    async fn submit(
        &self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        checkpoint: &ProgressCheckpointRequest,
        admit: &impl Fn() -> Result<()>,
    ) -> Result<CheckpointResult> {
        // Only replay this exact checkpoint. A snapshot alone cannot tell
        // whether the new revision belongs to this write or another player.
        let mut retried = false;
        loop {
            let request = self
                .request(Method::PUT, key, torrent_id, None, credential)
                .await?;
            admit()?;
            let failure = match request.json(checkpoint).send().await {
                Err(error) if error.is_builder() => return Err(error.into()),
                Err(error) => error.into(),
                Ok(response) if response.status() == reqwest::StatusCode::CONFLICT => {
                    let problem: torrplay_api::Problem = self.decode_response(response).await?;
                    if problem.r#type.as_str()
                        == "tag:skunkie.github.io,2026:torrplay/problems/stale-progress-save"
                    {
                        return Ok(CheckpointResult::Stale);
                    }
                    anyhow::bail!("the server rejected the progress checkpoint");
                }
                Ok(response) => {
                    ensure!(
                        response.status().is_success(),
                        "the server rejected the checkpoint ({})",
                        response.status()
                    );
                    match self.decode_response::<Box<Progress>>(response).await {
                        Ok(progress) => {
                            if let Some(revision) = progress.revision.clone() {
                                return Ok(CheckpointResult::Saved(progress, revision));
                            }
                            anyhow::anyhow!("a checkpoint response has no revision")
                        }
                        Err(error) => error,
                    }
                }
            };
            if retried {
                return Err(failure);
            }
            retried = true;
        }
    }

    /// Reconciles a pending final save before granting a new baseline.
    pub async fn recover_watch(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        may_submit: impl Fn() -> bool,
    ) -> RecoveryOutcome {
        self.recover(key, torrent_id, credential, may_submit, RecoveryMode::Watch)
            .await
    }

    /// Retry one final save and return the number left for this profile.
    /// A temporary torrent that has disappeared is retried on re-add.
    pub async fn recover_pending(
        &mut self,
        profile_id: &str,
        credential: Option<&str>,
        may_submit: impl Fn() -> bool,
    ) -> Result<usize> {
        let mut journal = self.journal.read().await?;
        journal
            .pending
            .retain(|entry| entry.key.profile_id == profile_id);
        ensure!(may_submit(), "progress recovery was canceled");
        let count = journal.pending.len();
        if count == 0 {
            self.retry_offset = 0;
            return Ok(0);
        }
        // Rotate past unavailable torrents so they cannot monopolize the
        // recovery lock or starve other saves.
        let index = self.retry_offset % count;
        let entry = &journal.pending[index];
        let mode = if self.checkpoint_for(&entry.key).is_some() {
            RecoveryMode::FinalSave
        } else {
            RecoveryMode::Background
        };
        let outcome = self
            .recover(&entry.key, &entry.torrent_id, credential, &may_submit, mode)
            .await;
        ensure!(may_submit(), "progress recovery was canceled");
        self.retry_offset = if outcome.settled { index } else { index + 1 };
        Ok(count - usize::from(outcome.settled))
    }

    /// Seed the native session's bounded retry loop from this origin's journal.
    pub async fn remote_retries(&self, profile_id: &str) -> Result<VecDeque<ProgressRetry>> {
        let Some(remote) = &self.remote else {
            return Ok(VecDeque::new());
        };
        let authorized = remote
            .authorized_torrent
            .as_ref()
            .context("progress recovery requires an authorized torrent")?;
        Ok(self
            .journal
            .read()
            .await?
            .pending
            .into_iter()
            .filter(|entry| {
                entry.key.profile_id == profile_id && authorized.info_hash == entry.key.info_hash
            })
            .map(|entry| ProgressRetry {
                marks_viewed: marks_viewed(&entry.sample),
                key: entry.key,
                torrent_id: authorized.id.clone(),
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
        may_submit: impl Fn() -> bool,
    ) -> RecoveryOutcome {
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
            if !may_submit() {
                return RecoveryOutcome::failed(anyhow::anyhow!("progress recovery was canceled"));
            }
            let Some(torrent) = self
                .remote
                .as_ref()
                .and_then(|remote| remote.authorized_torrent.as_ref())
            else {
                return RecoveryOutcome::failed(anyhow::anyhow!(
                    "progress recovery requires an authorized torrent"
                ));
            };
            if torrent.info_hash != key.info_hash {
                return RecoveryOutcome::failed(anyhow::anyhow!(
                    "progress recovery is outside the authorized torrent"
                ));
            }
            resolved = torrent.id.clone();
            resolved.as_str()
        } else {
            torrent_id
        };
        self.recover(
            key,
            torrent_id,
            credential,
            may_submit,
            RecoveryMode::Background,
        )
        .await
    }

    /// Prepare the incoming file's progress state before sending the episode load.
    pub async fn prepare_episode<'a>(
        &'a mut self,
        key: &'a ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        expects_final_save: bool,
        may_submit: impl Fn() -> bool,
    ) -> (EpisodeHandoff<'a>, RecoveryOutcome) {
        let handoff = EpisodeHandoff {
            incoming: key,
            previous_suspension: self.suspended.remove(key),
            active: self.active.take(),
            recovery: self,
            committed: false,
        };
        let recovery = &mut *handoff.recovery;
        let remote = recovery.is_remote();
        let mut outcome = recovery
            .resume_with_recovery(
                key,
                torrent_id,
                credential,
                !remote && expects_final_save,
                &may_submit,
            )
            .await;
        if !remote {
            // A trusted local player may start without progress. A failed
            // service check or a canceled switch must still reject the load.
            if let Err(error) = recovery.verify_local_service().await {
                outcome.result = Err(error);
            } else if !may_submit() {
                outcome.result = Err(anyhow::anyhow!("playback handoff was canceled"));
            } else if outcome.result.is_err() {
                if !recovery.saving_suspended(key) {
                    recovery.suspend_unconfirmed(key);
                }
                outcome.result = Ok(None);
            }
        }
        (handoff, outcome)
    }

    /// An empty journal cannot confirm a final save that failed before its
    /// sample was recorded. Keep reporting an unconfirmed save in that case.
    pub async fn recover_final_save(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        may_submit: impl Fn() -> bool,
    ) -> RecoveryOutcome {
        self.recover(
            key,
            torrent_id,
            credential,
            may_submit,
            RecoveryMode::FinalSave,
        )
        .await
    }

    pub async fn has_pending_final_save(&self, key: &ProgressKey) -> Result<bool> {
        Ok(self.journal.read().await?.find(key).is_some())
    }

    pub async fn pin_built_in_baseline(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        expected_revision: &str,
        may_submit: impl Fn() -> bool,
    ) -> Result<()> {
        ensure!(
            !self.saving_suspended(key),
            "saving is suspended for this video"
        );
        if self.checkpoint_for(key).is_some() {
            return Ok(());
        }
        let snapshot = self.snapshot(key, torrent_id, credential).await?;
        ensure!(may_submit(), "playback identity changed");
        if snapshot.revision != expected_revision {
            self.suspend_unconfirmed(key);
            anyhow::bail!("the saved playback progress changed after this watch started");
        }
        // A final already on disk predates the web player's resume snapshot.
        // Recover it without adopting its new revision for this watch.
        let awaiting_final = self.has_pending_final_save(key).await?;
        self.active = Some(ActiveCheckpoint {
            key: key.clone(),
            snapshot,
            awaiting_final,
        });
        Ok(())
    }

    pub async fn recover_if_pending(
        &mut self,
        key: &ProgressKey,
        torrent_id: &str,
        credential: Option<&str>,
        may_submit: impl Fn() -> bool,
    ) -> Result<()> {
        if self.has_pending_final_save(key).await? {
            self.recover_watch(key, torrent_id, credential, may_submit)
                .await
                .result?;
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
    ) -> SaveOutcome {
        let mut retention = Retention::NotRetained;
        let result = async {
            let admit = || {
                ensure!(may_submit(), "progress save was canceled");
                Ok(())
            };
            ensure!(
                !self.saving_suspended(key),
                "saving is suspended for this video"
            );
            admit()?;
            let mut journal = if terminal {
                let journal = self.journal.read().await?;
                if journal.find(key).is_some() {
                    retention = Retention::OlderSample;
                    anyhow::bail!("a pending final save is still unresolved");
                }
                Some(journal)
            } else {
                None
            };
            ensure!(
                !self.awaiting_final(key),
                "a pending final save is still unresolved"
            );
            let baseline = if let Some(active) = self.checkpoint_for(key) {
                active.snapshot.clone()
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
                base_revision: baseline.revision.clone(),
                sample,
            };
            let checkpoint = pending.checkpoint()?;
            if let Some(journal) = &mut journal {
                admit()?;
                journal.pending.push(pending);
                self.journal.persist(journal).await?;
                retention = Retention::CurrentSample;
            }
            self.active = Some(ActiveCheckpoint::confirmed(key, baseline.clone()));
            let outcome = match self
                .submit(key, torrent_id, credential, &checkpoint, &admit)
                .await?
            {
                CheckpointResult::Saved(progress, revision) => {
                    let progress = *progress;
                    self.active = Some(ActiveCheckpoint::confirmed(
                        key,
                        FileProgressSnapshot {
                            revision,
                            progress: Some(progress.clone()),
                            links: baseline.links,
                        },
                    ));
                    Ok(progress)
                }
                CheckpointResult::Stale => {
                    self.report_remote_conflict(key);
                    Err(anyhow::anyhow!(
                        "another client changed the saved playback progress"
                    ))
                }
            };
            if let Some(journal) = &mut journal {
                journal.remove(key);
                self.journal.persist(journal).await?;
                retention = Retention::NotRetained;
            }
            outcome
        }
        .await;
        SaveOutcome { result, retention }
    }
}

#[cfg(all(test, unix))]
pub(crate) use tests::start_test_companion;
#[cfg(test)]
pub(crate) use tests::two_pending_files;

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::Instant;

    use serde_json::{Value, json};

    use super::*;

    type MockRequest = (String, Value);

    const BASE_REVISION: &str = "11111111111111111111111111111111";
    const SAVED_REVISION: &str = "22222222222222222222222222222222";
    const NEXT_REVISION: &str = "33333333333333333333333333333333";
    const COMPETING_REVISION: &str = "44444444444444444444444444444444";
    const OUTGOING_REVISION: &str = "66666666666666666666666666666666";

    fn pending() -> PendingSave {
        PendingSave {
            key: ProgressKey {
                profile_id: "person".into(),
                info_hash: "a".repeat(40),
                file_id: "episode".into(),
            },
            torrent_id: "old-torrent".into(),
            base_revision: BASE_REVISION.into(),
            sample: ProgressUpdate {
                position_seconds: 95.0,
                duration_seconds: 100.0,
                viewed: false,
            },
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
            "http://127.0.0.1:0".parse()?,
            Client::new(),
            directory.path(),
            || false,
        )
        .await;
        let episode = pending();
        let mut other = pending();
        other.key.info_hash = "b".repeat(40);
        let mut other_profile = episode.clone();
        other_profile.key.profile_id = "another-person".into();
        recovery
            .journal
            .persist(&Journal::with_pending(vec![
                episode.clone(),
                other,
                other_profile,
            ]))
            .await?;
        assert!(
            recovery
                .remote_retries(&episode.key.profile_id)
                .await
                .is_err()
        );
        assert_eq!(
            recovery
                .recover_outgoing(&episode.key, &episode.torrent_id, None, || true)
                .await
                .result
                .unwrap_err()
                .to_string(),
            "progress recovery requires an authorized torrent"
        );
        recovery.authorize_remote_torrent("current-torrent", &episode.key.info_hash);

        let retries = recovery.remote_retries(&episode.key.profile_id).await?;
        assert_eq!(retries.len(), 1);
        assert_eq!(retries[0].key, episode.key);
        assert_eq!(retries[0].torrent_id, "current-torrent");
        assert_eq!(recovery.journal.read().await?.pending.len(), 3);
        Ok(())
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    #[tokio::test]
    async fn version_warning_identifies_only_the_incompatible_server_file() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let origin = Url::parse("https://remote.example:8443")?;
        let store = JournalStore::remote(directory.path(), &origin).await;
        fs::create_dir_all(store.path().parent().unwrap())?;
        fs::write(store.path(), b"{}")?;
        assert!(store.read().await.is_err());
        let required = store.version.required().unwrap();
        assert_eq!(required, 1);
        let warning = journal_warning(required, Some(&origin), None);
        assert!(warning.contains("format version 1 for progress.json"));
        let (_, path) = warning.split_once("\n\n").unwrap();
        assert_eq!(directory.path().join(path), store.path());
        assert!(!warning.contains("player-progress.json"));
        assert!(
            journal_warning(required, Some(&origin), Some("ru"))
                .contains("Для progress.json нужна версия формата 1")
        );
        assert_eq!(fs::read(store.path())?, b"{}");
        let other =
            JournalStore::remote(directory.path(), &Url::parse("https://remote.example")?).await;
        assert!(other.read().await.is_ok());
        assert_eq!(other.version.required(), None);
        Ok(())
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    #[tokio::test]
    async fn remote_journal_ownership_is_per_origin_and_lasts_for_the_session() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let url = Url::parse("https://remote.example")?;
        let first = JournalStore::remote(directory.path(), &url).await;
        first
            .persist(&Journal::with_pending(vec![pending()]))
            .await?;
        let same = url.join("/another-page")?;
        let mut waiting = std::pin::pin!(JournalStore::remote(directory.path(), &same));
        let other = Url::parse("https://remote.example:8443")?;
        let independent = tokio::select! {
            biased;
            _ = &mut waiting => anyhow::bail!("a second session acquired the same journal"),
            store = tokio::time::timeout(Duration::from_secs(3), JournalStore::remote(directory.path(), &other)) => store?,
        };
        assert!(independent.read().await?.pending.is_empty());
        drop(first);
        let reopened = tokio::time::timeout(Duration::from_secs(3), waiting).await?;
        assert_eq!(reopened.read().await?.pending[0].key, pending().key);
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
        let write = old
            .journal
            .write_task(&Journal::with_pending(vec![pending()]));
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
        assert_eq!(reopened.journal.read().await?.pending.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn the_local_recovery_journal_requires_and_writes_version_one() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let recovery = ProgressRecovery::new("http://127.0.0.1:8642/".parse()?, directory.path())?;
        let path = directory.path().join("player-progress.json");
        for unsupported in [r#"{"pending":[]}"#, r#"{"format_version":0,"pending":[]}"#] {
            fs::write(&path, unsupported)?;
            assert!(recovery.journal.read().await.is_err());
            assert_eq!(fs::read_to_string(&path)?, unsupported);
        }
        fs::remove_file(&path)?;
        recovery.journal.persist(&Journal::default()).await?;
        let written: Value = serde_json::from_reader(File::open(path)?)?;
        assert_eq!(written["format_version"], 1);
        assert_eq!(written["pending"], json!([]));
        Ok(())
    }

    #[tokio::test]
    async fn a_full_journal_preserves_existing_saves_and_reuses_freed_space() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = JournalStore::local(directory.path());
        let mut journal = Journal::default();
        for id in 0..journal::MAX_PENDING {
            let mut save = pending();
            save.key.file_id = id.to_string();
            journal.pending.push(save);
        }
        store.persist(&journal).await?;
        journal.pending.push(pending());
        assert!(store.persist(&journal).await.is_err());
        let stored = store.read().await?;
        assert_eq!(stored.pending.len(), journal::MAX_PENDING);
        assert!(stored.find(&pending().key).is_none());
        journal.remove(&stored.pending[0].key);
        store.persist(&journal).await?;
        assert!(store.read().await?.find(&pending().key).is_some());
        let mut huge = pending();
        huge.torrent_id = "a".repeat(1024 * 1024);
        assert!(
            store
                .persist(&Journal::with_pending(vec![huge]))
                .await
                .is_err()
        );
        assert_eq!(store.read().await?.pending.len(), journal::MAX_PENDING);
        Ok(())
    }

    pub(crate) async fn two_pending_files(
        directory: &Path,
        first_missing: bool,
    ) -> Result<(ProgressRecovery, tokio::task::JoinHandle<Result<()>>)> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin = format!("http://{}/", listener.local_addr()?).parse()?;
        let recovery = ProgressRecovery::new(origin, directory)?;
        let mut other = pending();
        other.key.file_id = "other".into();
        recovery
            .journal
            .persist(&Journal::with_pending(vec![pending(), other]))
            .await?;
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.contains("/progress/episode/snapshot "));
            if first_missing {
                reply_status(&mut response, "404 Not Found", json!({}))?;
            } else {
                reply(&mut response, snapshot_at(COMPETING_REVISION, 10.0))?;
            }
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.contains("/progress/other/snapshot "));
            reply(&mut response, snapshot_at(COMPETING_REVISION, 10.0))
        });
        Ok((recovery, server))
    }

    #[tokio::test]
    async fn background_polls_rotate_past_an_unavailable_torrent() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let (mut recovery, server) = two_pending_files(directory.path(), true).await?;
        let first = recovery.recover_pending("person", None, || true).await?;
        let second = recovery.recover_pending("person", None, || true).await?;
        server.await??;
        assert_eq!(first, 2);
        assert_eq!(second, 1);
        assert!(
            recovery
                .journal
                .read()
                .await?
                .find(&pending().key)
                .is_some()
        );
        assert_eq!(recovery.journal.read().await?.pending.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn background_retry_after_restart_uses_the_readded_torrent_even_if_the_first_save_failed()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let mut recovery = ProgressRecovery::new(origin.clone(), directory.path())?;
        recovery
            .journal
            .persist(&Journal::with_pending(vec![pending()]))
            .await?;
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            for retry in [false, true] {
                let (mut response, (line, _)) = next_request(&listener, deadline)?;
                assert!(
                    line.contains("/torrents/new-torrent/progress/episode/snapshot "),
                    "{line}"
                );
                reply(&mut response, snapshot_at(BASE_REVISION, 17.0))?;
                let (mut response, (line, body)) = next_request(&listener, deadline)?;
                assert!(
                    line.contains("/torrents/new-torrent/progress/episode "),
                    "{line}"
                );
                assert_eq!(body["expected_revision"], BASE_REVISION);
                assert_eq!(body["progress"]["position_seconds"], 95.0);
                if retry {
                    reply(&mut response, saved_progress(NEXT_REVISION, 0.0, true))?;
                } else {
                    reply_status(&mut response, "503 Service Unavailable", json!({}))?;
                }
            }
            Ok(())
        });
        let first = recovery
            .recover_watch(&pending().key, "new-torrent", None, || true)
            .await;
        drop(recovery);
        let mut reopened = ProgressRecovery::new(origin, directory.path())?;
        let remaining = reopened.recover_pending("person", None, || true).await;
        server.await??;
        assert!(first.result.is_err() && !first.settled);
        assert_eq!(remaining?, 0);
        assert!(reopened.journal.read().await?.pending.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn a_completion_survives_reopening_the_journal() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let recovery = ProgressRecovery::new("http://127.0.0.1:12345/".parse()?, directory.path())?;
        recovery
            .journal
            .persist(&Journal::with_pending(vec![pending()]))
            .await?;
        let reopened = ProgressRecovery::new("http://127.0.0.1:23456/".parse()?, directory.path())?;
        let journal = reopened.journal.read().await?;
        let entry = &journal.pending[0];
        assert_eq!(entry.key, pending().key);
        assert_eq!(entry.sample.position_seconds, 95.0);
        assert_eq!(entry.base_revision, BASE_REVISION);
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
            let file = pending();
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
                ..pending().key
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
            let mut endpoints = std::collections::HashSet::from([
                format!("{path} "),
                format!("{path}/configuration "),
            ]);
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
        let body: Value = if contents.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&contents)?
        };
        if start.starts_with("PUT ") && start.contains("/progress/") {
            let request: ProgressCheckpointRequest = serde_json::from_value(body.clone())?;
            for field in [&request.expected_revision, &request.checkpoint_id] {
                assert_eq!(field.len(), 32);
                assert!(
                    field
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                );
            }
        }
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
    pub(crate) async fn start_test_companion(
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
            let pending = pending();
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
    #[cfg(unix)]
    #[tokio::test]
    async fn a_journaled_completion_does_not_confirm_a_replay_drained_at_close() -> Result<()> {
        use crate::player_session::{
            EpisodeNavigation, EpisodeOrder, FilePlayback, SessionAction, SessionControl,
            UnconfirmedProgress,
        };
        use std::os::unix::fs::PermissionsExt;
        use tokio::sync::{mpsc, oneshot, watch};
        let directory = tempfile::tempdir()?;
        let player = directory.path().join("player");
        fs::write(
            &player,
            r#"#!/bin/sh
read -r url
printf '%s\n' '{"event":"position","position":17,"duration":100}'
while read -r cmd; do :; done
printf '%s\n' '{"event":"completed","position":100,"duration":100}' '{"event":"closed","position":12,"duration":100,"completed":false}'
"#,
        )?;
        fs::set_permissions(&player, fs::Permissions::from_mode(0o700))?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let mut recovery = ProgressRecovery::new(origin.clone(), directory.path())?;
        let file = pending();
        recovery.active = Some(ActiveCheckpoint::confirmed(
            &file.key,
            serde_json::from_value(snapshot_at(BASE_REVISION, 17.0))?,
        ));
        let media = recovery.native_media_url(origin.clone())?;
        let companion = start_test_companion(&player, &origin).await?;
        let (close, action) = watch::channel(SessionAction::Play);
        let (_focus, focus) = mpsc::channel(1);
        let (ready, started) = oneshot::channel();
        let current = watch::channel(file.key.file_id.clone()).0;
        let (result, closed) = tokio::join!(
            companion.run(
                &mut recovery,
                FilePlayback {
                    key: file.key,
                    torrent_id: file.torrent_id,
                    credential: None,
                    start_at: Some(17.0),
                    series: false,
                    title: None
                },
                media,
                EpisodeNavigation::new(EpisodeOrder::default(), origin, current),
                SessionControl {
                    action,
                    focus,
                    ready,
                    allow_startup_recovery: true,
                    unconfirmed: Arc::default(),
                    authority: ProgressIdentity::default().authority()
                }
            ),
            async {
                started.await??;
                close.send(SessionAction::Finish)?;
                let listener = tokio::net::TcpListener::from_std({
                    listener.set_nonblocking(true)?;
                    listener
                })?;
                let (socket, _) =
                    tokio::time::timeout(Duration::from_secs(5), listener.accept()).await??;
                drop(socket);
                Ok::<_, anyhow::Error>(())
            },
        );
        closed?;
        assert!(result.is_err_and(|error| error.is::<UnconfirmedProgress>()));
        assert_eq!(
            recovery.journal.read().await?.pending[0]
                .sample
                .position_seconds,
            100.0
        );
        assert!(recovery.has_unretained_final("person"));
        Ok(())
    }

    #[tokio::test]
    async fn an_empty_journal_does_not_confirm_a_lost_completion() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut recovery =
            ProgressRecovery::new("http://127.0.0.1:12345/".parse()?, directory.path())?;
        let fixture = pending();
        let result = recovery
            .recover_final_save(&fixture.key, &fixture.torrent_id, None, || true)
            .await
            .result;
        match result {
            Err(error) => assert_eq!(
                error.to_string(),
                "the unconfirmed final save was not retained"
            ),
            Ok(_) => anyhow::bail!("an empty journal confirmed a completion"),
        }
        Ok(())
    }

    fn test_progress(position: f64, viewed: bool) -> Value {
        json!({
            "position_seconds": position, "duration_seconds": 100.0,
            "viewed": viewed, "updated_at": "2026-01-01T00:00:00Z",
            "completion_ratio": position / 100.0, "file_id": "episode",
            "viewed_at": viewed.then_some("2026-01-01T00:00:00Z"),
            "links": {"self": "/", "profile": "/", "torrent": "/", "file": "/", "content": "/"},
        })
    }

    fn snapshot_at(revision: &str, position: f64) -> Value {
        json!({
            "revision": revision, "progress": test_progress(position, false),
            "links": {"self": "/snapshot", "progress": "/"},
        })
    }

    fn checkpoint_response(revision: &str, position: f64) -> Value {
        saved_progress(revision, position, false)
    }

    fn saved_progress(revision: &str, position: f64, viewed: bool) -> Value {
        let mut progress = test_progress(position, viewed);
        progress["revision"] = json!(revision);
        progress
    }

    #[tokio::test]
    async fn rejection_or_cancellation_prevents_a_second_checkpoint() -> Result<()> {
        for cancel in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            listener.set_nonblocking(true)?;
            let origin = format!("http://{}/", listener.local_addr()?).parse()?;
            let directory = tempfile::tempdir()?;
            let mut recovery = ProgressRecovery::new(origin, directory.path())?;
            let file = pending();
            recovery.active = Some(ActiveCheckpoint::confirmed(
                &file.key,
                serde_json::from_value(snapshot_at(BASE_REVISION, 17.0))?,
            ));
            let identity = ProgressIdentity::default();
            let authority = identity.authority();
            let server = tokio::task::spawn_blocking(move || -> Result<_> {
                let (mut response, (line, _)) =
                    next_request(&listener, Instant::now() + Duration::from_secs(5))?;
                assert!(line.starts_with("PUT "));
                if cancel {
                    identity.invalidate();
                } else {
                    reply_status(&mut response, "403 Forbidden", json!({"status": 403}))?;
                }
                Ok(listener)
            });
            let saved = recovery
                .save(
                    &file.key,
                    &file.torrent_id,
                    None,
                    file.sample,
                    false,
                    || authority.admits_write(),
                )
                .await
                .result;
            let listener = server.await??;
            assert!(saved.is_err());
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn canceling_episode_preparation_restores_the_outgoing_watch() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin = format!("http://{}/", listener.local_addr()?).parse()?;
        let directory = tempfile::tempdir()?;
        let mut recovery = ProgressRecovery::new(origin, directory.path())?;
        let incoming = pending();
        let mut outgoing = incoming.key.clone();
        outgoing.file_id = "outgoing".into();
        recovery.active = Some(ActiveCheckpoint {
            key: outgoing.clone(),
            snapshot: serde_json::from_value(snapshot_at(OUTGOING_REVISION, 17.0))?,
            awaiting_final: true,
        });
        recovery.suspend_unconfirmed(&incoming.key);
        let server = tokio::task::spawn_blocking(move || {
            next_request(&listener, Instant::now() + Duration::from_secs(5))
        });
        let (socket, (line, _)) = tokio::select! {
            request = server => request??,
            _ = recovery.prepare_episode(&incoming.key, &incoming.torrent_id, None, false, || true) =>
                anyhow::bail!("episode preparation finished before the server replied"),
        };
        assert!(line.contains("/progress/episode/snapshot "));
        drop(socket);
        assert!(recovery.saving_suspended(&incoming.key));
        assert!(recovery.awaiting_final(&outgoing));
        let ActiveCheckpoint { key, snapshot, .. } =
            recovery.active.context("missing outgoing revision")?;
        assert_eq!(key, outgoing);
        assert_eq!(snapshot.revision, OUTGOING_REVISION);
        Ok(())
    }

    #[tokio::test]
    async fn abandoning_a_prepared_episode_keeps_its_final_save_settled() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin = format!("http://{}/", listener.local_addr()?).parse()?;
        let directory = tempfile::tempdir()?;
        let mut recovery = ProgressRecovery::new(origin, directory.path())?;
        let incoming = pending();
        recovery
            .journal
            .persist(&Journal::with_pending(vec![incoming.clone()]))
            .await?;
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.contains("/progress/episode/snapshot "));
            reply(&mut response, snapshot_at(BASE_REVISION, 17.0))?;
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT "));
            reply(&mut response, saved_progress(SAVED_REVISION, 0.0, true))
        });
        let (handoff, outcome) = recovery
            .prepare_episode(&incoming.key, &incoming.torrent_id, None, true, || true)
            .await;
        server.await??;
        assert!(outcome.settled);
        let completed = outcome.result?.unwrap();
        assert!(completed.viewed);
        assert_eq!(completed.position_seconds, 0.0);
        drop(handoff);
        assert!(recovery.active.is_none());
        assert!(!recovery.has_pending_final_save(&incoming.key).await?);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_return_load_keeps_the_outgoing_close_revision_and_settled_retry() -> Result<()>
    {
        const SECOND_FILE_REVISION: &str = "55555555555555555555555555555555";

        use crate::player_session::{
            EpisodeNavigation, EpisodeOrder, FilePlayback, SessionAction, SessionControl,
        };
        use std::os::unix::fs::PermissionsExt;
        use std::pin::Pin;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::task::{Context, Poll};
        use tokio::io::AsyncWrite;
        use tokio::process::ChildStdin;
        use tokio::sync::{mpsc, oneshot, watch};

        // Request a graceful drain exactly when the real pipe breaks. Sending
        // Finish earlier would cancel preparation before the load is written.
        struct FinishOnError(ChildStdin, watch::Sender<SessionAction>);
        impl AsyncWrite for FinishOnError {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                let result = Pin::new(&mut self.0).poll_write(cx, buf);
                if let Poll::Ready(Err(_)) = &result {
                    assert_eq!(buf.first(), Some(&b'l'), "expected the return load command");
                    let load: Value = serde_json::from_slice(&buf[1..]).unwrap();
                    assert_eq!(load["sequence"], 2);
                    assert_eq!(load["start_at"], 23.0);
                    self.1.send_replace(SessionAction::Finish);
                }
                result
            }

            fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Pin::new(&mut self.0).poll_flush(cx)
            }

            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.0).poll_shutdown(cx)
            }
        }

        let directory = tempfile::tempdir()?;
        let player = directory.path().join("player");
        fs::write(
            &player,
            r#"#!/bin/sh
set -e
read -r url
echo '{"event":"position","position":17,"duration":100}'
read -r buttons
echo '{"event":"switch","direction":"next","position":23,"duration":100}'
read -r load
exec 0<&-
echo '{"event":"switch","direction":"previous","sequence":1,"position":31,"duration":100}'
echo '{"event":"closed","sequence":1,"position":37,"duration":100}'
"#,
        )?;
        fs::set_permissions(&player, fs::Permissions::from_mode(0o700))?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let mut recovery = ProgressRecovery::new(origin.clone(), directory.path())?;
        let file = pending();
        let playback = FilePlayback {
            key: file.key,
            torrent_id: file.torrent_id,
            credential: None,
            start_at: Some(17.0),
            series: true,
            title: None,
        };
        recovery.active = Some(ActiveCheckpoint::confirmed(
            &playback.key,
            serde_json::from_value(snapshot_at(BASE_REVISION, 17.0))?,
        ));
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(8);
            let request = |path: &str| -> Result<_> {
                let (socket, (line, body)) = next_request(&listener, deadline)?;
                ensure!(line.contains(path), "expected {path}, got {line}");
                Ok((socket, body))
            };
            let episode = |id: &str, number: i32| {
                json!({
                    "id": id, "media_type": "video/mp4", "path": [id], "size_bytes": 100,
                    "episode": {"season": 1, "number": number},
                    "links": {"self": "/", "content": "/", "preloads": "/", "torrent": "/", "viewings": "/"}
                })
            };
            let (mut response, _) = request("/files?page_size=200")?;
            reply(
                &mut response,
                json!({"items": [episode("episode", 1), episode("second", 2)], "links": {"self": "/"}}),
            )?;

            // Leave the first file's position in the retry queue on the way out.
            let (mut response, _) = request("POST /api/v1/playback-tokens ")?;
            response.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;
            let (mut response, first) = request("/progress/episode ")?;
            assert_eq!(first["progress"]["position_seconds"], 23.0);
            reply_status(&mut response, "503 Service Unavailable", json!({}))?;
            let (mut response, _) = request("/progress/second/snapshot ")?;
            reply(&mut response, snapshot_at(SECOND_FILE_REVISION, 25.0))?;

            // Save the outgoing file and settle the earlier retry before load.
            let (mut response, _) = request("POST /api/v1/playback-tokens ")?;
            response.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")?;
            let (mut response, second) = request("/progress/second ")?;
            assert_eq!(second["expected_revision"], SECOND_FILE_REVISION);
            assert_eq!(second["progress"]["position_seconds"], 31.0);
            reply(&mut response, checkpoint_response(OUTGOING_REVISION, 31.0))?;
            let (mut response, _) = request("/progress/episode/snapshot ")?;
            reply(&mut response, snapshot_at(BASE_REVISION, 17.0))?;
            let (mut response, retry) = request("/progress/episode ")?;
            assert_eq!(retry["progress"], first["progress"]);
            reply(&mut response, checkpoint_response(SAVED_REVISION, 23.0))?;

            let (mut response, close) = request("/progress/second ")?;
            assert_eq!(close["expected_revision"], OUTGOING_REVISION);
            assert_eq!(close["progress"]["position_seconds"], 37.0);
            reply(&mut response, checkpoint_response(NEXT_REVISION, 37.0))
        });

        let (finish, action) = watch::channel(SessionAction::Play);
        let (_focus, focus) = mpsc::channel(1);
        let (ready, started) = oneshot::channel();
        let (current, selected) = watch::channel(playback.key.file_id.clone());
        let unconfirmed = Arc::new(AtomicBool::new(false));
        let order = EpisodeOrder::read(&recovery, &playback).await?;
        let media = recovery.native_media_url(origin.clone())?;
        let companion = start_test_companion(&player, &origin)
            .await?
            .map_input(|pipe| FinishOnError(pipe, finish));
        let result = companion
            .run(
                &mut recovery,
                playback,
                media,
                EpisodeNavigation::new(order, origin, current),
                SessionControl {
                    action,
                    focus,
                    ready,
                    allow_startup_recovery: true,
                    unconfirmed: unconfirmed.clone(),
                    authority: ProgressIdentity::default().authority(),
                },
            )
            .await;
        server.await??;
        started.await??;
        assert_eq!(
            result.unwrap_err().downcast::<io::Error>()?.kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(*selected.borrow(), "second");
        assert!(!unconfirmed.load(Ordering::Acquire));
        assert!(recovery.journal.read().await?.pending.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn dropping_background_recovery_preserves_the_active_checkpoint() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin = format!("http://{}/", listener.local_addr()?).parse()?;
        let directory = tempfile::tempdir()?;
        let mut recovery = ProgressRecovery::new(origin, directory.path())?;
        let active = pending();
        let mut outgoing = pending();
        outgoing.key.file_id = "outgoing".into();
        outgoing.base_revision = OUTGOING_REVISION.into();
        recovery.active = Some(ActiveCheckpoint {
            key: active.key.clone(),
            snapshot: serde_json::from_value(snapshot_at(BASE_REVISION, 17.0))?,
            awaiting_final: true,
        });
        recovery
            .journal
            .persist(&Journal::with_pending(vec![outgoing.clone()]))
            .await?;
        let server = tokio::task::spawn_blocking(move || {
            next_request(&listener, Instant::now() + Duration::from_secs(5))
        });
        // Keep the socket open until the recovery future has been dropped.
        let (socket, (line, _)) = tokio::select! {
            request = server => request??,
            _ = recovery.recover_outgoing(&outgoing.key, &outgoing.torrent_id, None, || true) =>
                anyhow::bail!("background recovery returned before the server replied"),
        };
        assert!(line.contains("/progress/outgoing/snapshot "));
        drop(socket);
        assert!(recovery.resume_unconfirmed(&active.key));
        assert!(!recovery.resume_unconfirmed(&outgoing.key));
        let ActiveCheckpoint { key, snapshot, .. } =
            recovery.active.context("lost the active revision")?;
        assert_eq!(key, active.key);
        assert_eq!(snapshot.revision, BASE_REVISION);
        Ok(())
    }

    #[tokio::test]
    async fn a_superseded_final_save_settles_without_rebasing_the_watch() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin = format!("http://{}/", listener.local_addr()?).parse()?;
        let directory = tempfile::tempdir()?;
        let mut recovery = ProgressRecovery::new(origin, directory.path())?;
        let file = pending();
        recovery.active = Some(ActiveCheckpoint::confirmed(
            &file.key,
            serde_json::from_value(snapshot_at(BASE_REVISION, 17.0))?,
        ));
        recovery
            .journal
            .persist(&Journal::with_pending(vec![file.clone()]))
            .await?;
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let (mut response, (line, _)) =
                next_request(&listener, Instant::now() + Duration::from_secs(5))?;
            assert!(line.contains("/progress/episode/snapshot "));
            reply(&mut response, snapshot_at(COMPETING_REVISION, 42.0))
        });
        let outcome = recovery
            .recover_final_save(&file.key, &file.torrent_id, None, || true)
            .await;
        server.await??;
        assert!(outcome.settled);
        assert!(outcome.result.is_err());
        assert!(recovery.saving_suspended(&file.key));
        assert!(!recovery.has_pending_final_save(&file.key).await?);
        assert_eq!(recovery.active.unwrap().snapshot.revision, BASE_REVISION);
        Ok(())
    }

    #[tokio::test]
    async fn two_lost_replies_do_not_rebase_the_next_sample_in_the_same_watch() -> Result<()> {
        for built_in in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            listener.set_nonblocking(true)?;
            let origin = format!("http://{}/", listener.local_addr()?).parse()?;
            let directory = tempfile::tempdir()?;
            let mut recovery = ProgressRecovery::new(origin, directory.path())?;
            let file = pending();
            let server = tokio::task::spawn_blocking(move || -> Result<()> {
                let deadline = Instant::now() + Duration::from_secs(5);
                let (mut response, (line, _)) = next_request(&listener, deadline)?;
                assert!(line.contains("/snapshot "));
                reply(&mut response, snapshot_at(BASE_REVISION, 17.0))?;
                let (lost, (line, checkpoint)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("PUT "));
                drop(lost);
                let (lost, (line, retry)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("PUT "));
                assert_eq!(checkpoint, retry);
                drop(lost);
                let (mut response, (line, body)) = next_request(&listener, deadline)?;
                if built_in {
                    assert!(line.starts_with("PUT "));
                    assert_ne!(body["checkpoint_id"], checkpoint["checkpoint_id"]);
                    assert_eq!(body["expected_revision"], BASE_REVISION);
                    reply_status(
                        &mut response,
                        "409 Conflict",
                        json!({
                            "type": "tag:skunkie.github.io,2026:torrplay/problems/stale-progress-save",
                            "title": "Stale progress save", "status": 409,
                        }),
                    )
                } else {
                    assert!(line.contains("/snapshot "));
                    reply(&mut response, snapshot_at(COMPETING_REVISION, 42.0))
                }
            });
            let (key, torrent) = (&file.key, &file.torrent_id);
            recovery
                .recover_watch(key, torrent, None, || true)
                .await
                .result?;
            let mut sample = file.sample;
            sample.position_seconds = 25.0;
            assert!(
                recovery
                    .save(key, torrent, None, sample.clone(), false, || true)
                    .await
                    .result
                    .is_err()
            );
            if built_in {
                recovery
                    .pin_built_in_baseline(key, torrent, None, BASE_REVISION, || true)
                    .await?;
                recovery
                    .recover_if_pending(key, torrent, None, || true)
                    .await?;
                sample.position_seconds = 35.0;
                assert!(
                    recovery
                        .save(key, torrent, None, sample, false, || true)
                        .await
                        .result
                        .is_err()
                );
            } else {
                assert!(
                    recovery
                        .recover_watch(key, torrent, None, || true)
                        .await
                        .result
                        .is_err()
                );
            }
            server.await??;
            assert!(recovery.saving_suspended(key));
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_unconfirmed_periodic_reply_replays_the_checkpoint_and_continues_saving()
    -> Result<()> {
        for (status, missing_revision) in
            [("201 Created", false), ("200 OK", false), ("200 OK", true)]
        {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            listener.set_nonblocking(true)?;
            let origin = format!("http://{}/", listener.local_addr()?).parse()?;
            let directory = tempfile::tempdir()?;
            let fixture = pending();
            let server = tokio::task::spawn_blocking(move || -> Result<()> {
                let deadline = Instant::now() + Duration::from_secs(8);
                let (mut response, (line, _)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("GET ") && line.contains("/snapshot "));
                reply(&mut response, snapshot_at(BASE_REVISION, 17.0))?;
                let (mut lost, (line, first)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
                assert_eq!(first["expected_revision"], BASE_REVISION);
                if missing_revision {
                    reply(&mut lost, test_progress(25.0, false))?;
                }
                drop(lost);
                let (mut response, (line, retry)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("PUT "));
                assert_eq!(first, retry);
                reply_status(
                    &mut response,
                    status,
                    checkpoint_response(SAVED_REVISION, 25.0),
                )?;
                let (mut response, (line, next)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("PUT "));
                assert_eq!(next["expected_revision"], SAVED_REVISION);
                assert_ne!(next["checkpoint_id"], first["checkpoint_id"]);
                reply(&mut response, checkpoint_response(NEXT_REVISION, 35.0))
            });
            let mut recovery = ProgressRecovery::new(origin, directory.path())?;
            let (key, torrent) = (&fixture.key, &fixture.torrent_id);
            recovery
                .recover_watch(key, torrent, None, || true)
                .await
                .result?;
            for position in [25.0, 35.0] {
                let mut sample = fixture.sample.clone();
                sample.position_seconds = position;
                let saved = recovery
                    .save(key, torrent, None, sample, false, || true)
                    .await
                    .result?;
                assert_eq!(saved.position_seconds, position);
                assert!(!recovery.journal.path().exists());
            }
            server.await??;
        }
        Ok(())
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    #[tokio::test]
    async fn a_stale_periodic_retry_reports_the_remote_conflict_once() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin = format!("http://{}/", listener.local_addr()?).parse()?;
        let directory = tempfile::tempdir()?;
        let fixture = pending();
        let notices = Arc::new(AtomicUsize::new(0));
        let notice_count = notices.clone();
        let mut recovery =
            ProgressRecovery::for_remote(origin, Client::new(), directory.path(), move || {
                notice_count.fetch_add(1, Ordering::Relaxed);
                true
            })
            .await;
        let server = tokio::task::spawn_blocking(move || -> Result<_> {
            let deadline = Instant::now() + Duration::from_secs(8);
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("GET ") && line.contains("/snapshot "));
            reply(&mut response, snapshot_at(BASE_REVISION, 17.0))?;
            let (lost, (line, first)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
            assert_eq!(first["expected_revision"], BASE_REVISION);
            drop(lost);
            let (mut response, (line, retry)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
            assert_eq!(retry, first);
            reply_status(
                &mut response,
                "409 Conflict",
                json!({
                    "type": "tag:skunkie.github.io,2026:torrplay/problems/stale-progress-save",
                    "title": "Stale progress save", "status": 409,
                }),
            )?;
            Ok(listener)
        });
        let (key, torrent) = (&fixture.key, &fixture.torrent_id);
        recovery
            .recover_watch(key, torrent, None, || true)
            .await
            .result?;
        let result = recovery
            .save(key, torrent, None, fixture.sample.clone(), false, || true)
            .await
            .result;
        let listener = server.await??;
        assert!(result.is_err());
        assert!(recovery.saving_suspended(key));
        assert!(recovery.conflict_reported(key));
        assert!(
            recovery
                .save(key, torrent, None, fixture.sample, true, || true)
                .await
                .result
                .is_err()
        );
        assert_eq!(notices.load(Ordering::Relaxed), 1);
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_confirmed_completion_allows_replay_after_journal_cleanup_recovers() -> Result<()> {
        for recovered_save in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            listener.set_nonblocking(true)?;
            let origin = format!("http://{}/", listener.local_addr()?).parse()?;
            let directory = tempfile::tempdir()?;
            let fixture = pending();
            let mut recovery = ProgressRecovery::new(origin, directory.path())?;
            let journal = recovery.journal.path().to_owned();
            let backup = journal.with_extension("backup");
            let server = tokio::task::spawn_blocking({
                let (journal, backup) = (journal.clone(), backup.clone());
                move || -> Result<()> {
                    let deadline = Instant::now() + Duration::from_secs(8);
                    let (mut response, (line, _)) = next_request(&listener, deadline)?;
                    assert!(line.starts_with("GET ") && line.contains("/snapshot "));
                    reply(&mut response, snapshot_at(BASE_REVISION, 17.0))?;
                    let (mut response, (line, mut body)) = next_request(&listener, deadline)?;
                    assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
                    if recovered_save {
                        drop(response);
                        let (lost, (line, retry)) = next_request(&listener, deadline)?;
                        assert!(line.starts_with("PUT "));
                        assert_eq!(retry, body);
                        drop(lost);
                        let (mut read, (line, _)) = next_request(&listener, deadline)?;
                        assert!(line.starts_with("GET ") && line.contains("/snapshot "));
                        reply(&mut read, snapshot_at(BASE_REVISION, 17.0))?;
                        let (retry, (line, sample)) = next_request(&listener, deadline)?;
                        assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
                        response = retry;
                        body = sample;
                    }
                    assert_eq!(body["expected_revision"], BASE_REVISION);
                    assert_eq!(body["progress"]["position_seconds"], 95.0);
                    assert_eq!(Journal::read(&journal)?.pending.len(), 1);
                    // Fail only cleanup, after the completion has been durably journaled.
                    fs::rename(&journal, &backup)?;
                    fs::create_dir(&journal)?;
                    reply(&mut response, saved_progress(SAVED_REVISION, 0.0, true))?;
                    let (mut response, (line, _)) = next_request(&listener, deadline)?;
                    assert!(line.starts_with("GET ") && line.contains("/snapshot "));
                    let mut snapshot = snapshot_at(SAVED_REVISION, 0.0);
                    snapshot["progress"] = test_progress(0.0, true);
                    reply(&mut response, snapshot)?;
                    let (mut response, (line, body)) = next_request(&listener, deadline)?;
                    assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
                    assert_eq!(body["expected_revision"], SAVED_REVISION);
                    assert_eq!(body["progress"]["position_seconds"], 23.0);
                    assert_eq!(body["progress"]["viewed"], true);
                    reply(&mut response, saved_progress(NEXT_REVISION, 23.0, true))
                }
            });
            let (key, torrent) = (&fixture.key, &fixture.torrent_id);
            recovery
                .recover_watch(key, torrent, None, || true)
                .await
                .result?;
            let result = recovery
                .save(key, torrent, None, fixture.sample, true, || true)
                .await
                .result;
            assert!(result.is_err());
            if recovered_save {
                assert!(
                    recovery
                        .recover_final_save(key, torrent, None, || true)
                        .await
                        .result
                        .is_err()
                );
            }
            fs::remove_dir(&journal)?;
            fs::rename(&backup, &journal)?;
            let replay = async {
                let completed = recovery
                    .recover_final_save(key, torrent, None, || true)
                    .await
                    .result?
                    .context("missing confirmed completion")?;
                assert!(completed.viewed);
                assert_eq!(completed.position_seconds, 0.0);
                assert!(!recovery.saving_suspended(key));
                let saved = recovery
                    .save(
                        key,
                        torrent,
                        None,
                        ProgressUpdate {
                            position_seconds: 23.0,
                            duration_seconds: 100.0,
                            viewed: false,
                        },
                        true,
                        || true,
                    )
                    .await
                    .result?;
                assert_eq!(saved.position_seconds, 23.0);
                assert!(!recovery.has_pending_final_save(key).await?);
                Ok::<_, anyhow::Error>(())
            }
            .await;
            let served = server.await?;
            replay?;
            served?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_disconnected_final_save_replays_on_reopen_only_if_its_revision_matches() -> Result<()>
    {
        for advanced in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            listener.set_nonblocking(true)?;
            let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
            let directory = tempfile::tempdir()?;
            let fixture = pending();
            let server = tokio::task::spawn_blocking(move || -> Result<_> {
                let deadline = Instant::now() + Duration::from_secs(8);
                let (mut response, (_, _)) = next_request(&listener, deadline)?;
                reply(&mut response, snapshot_at(BASE_REVISION, 17.0))?;
                let (lost, (line, saved)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
                drop(lost);
                let (lost, (line, retry)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("PUT "));
                assert_eq!(retry, saved);
                drop(lost);
                let (mut response, (line, _)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("GET ") && line.contains("/snapshot "));
                if advanced {
                    reply(&mut response, snapshot_at(COMPETING_REVISION, 42.0))?;
                } else {
                    reply(&mut response, snapshot_at(BASE_REVISION, 17.0))?;
                    let (mut response, (line, retry)) = next_request(&listener, deadline)?;
                    assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
                    assert_eq!(retry["expected_revision"], saved["expected_revision"]);
                    assert_eq!(retry["progress"], saved["progress"]);
                    reply(&mut response, saved_progress(SAVED_REVISION, 0.0, true))?;
                }
                Ok(listener)
            });
            let mut recovery = ProgressRecovery::new(origin.clone(), directory.path())?;
            let (key, torrent) = (&fixture.key, &fixture.torrent_id);
            recovery
                .recover_watch(key, torrent, None, || true)
                .await
                .result?;
            assert!(
                recovery
                    .save(key, torrent, None, fixture.sample, true, || true)
                    .await
                    .result
                    .is_err()
            );
            assert_eq!(recovery.journal.read().await?.pending.len(), 1);
            drop(recovery);
            let mut reopened = ProgressRecovery::new(origin, directory.path())?;
            let current = reopened
                .recover_watch(key, torrent, None, || true)
                .await
                .result?;
            let current = current.context("missing position on reopen")?;
            assert_eq!(current.position_seconds, if advanced { 42.0 } else { 0.0 });
            assert_eq!(current.viewed, !advanced);
            assert!(reopened.journal.read().await?.pending.is_empty());
            let listener = server.await??;
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_built_in_save_cannot_adopt_a_revision_newer_than_its_resume_read() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin = format!("http://{}/", listener.local_addr()?).parse()?;
        let directory = tempfile::tempdir()?;
        let file = pending();
        let server = tokio::task::spawn_blocking(move || -> Result<_> {
            let deadline = Instant::now() + Duration::from_secs(8);
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("GET ") && line.contains("/snapshot "));
            reply(&mut response, snapshot_at(COMPETING_REVISION, 70.0))?;
            Ok(listener)
        });
        let mut recovery = ProgressRecovery::new(origin, directory.path())?;
        recovery.begin_built_in_visit(BuiltInVisit {
            document: 1,
            number: 1,
        })?;
        assert!(
            recovery
                .pin_built_in_baseline(&file.key, &file.torrent_id, None, BASE_REVISION, || true)
                .await
                .is_err()
        );
        assert!(recovery.saving_suspended(&file.key));
        assert!(
            recovery
                .save(
                    &file.key,
                    &file.torrent_id,
                    None,
                    file.sample,
                    false,
                    || true
                )
                .await
                .result
                .is_err()
        );
        let listener = server.await??;
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_built_in_watch_cannot_replace_a_final_recovered_after_resume() -> Result<()> {
        for background in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            listener.set_nonblocking(true)?;
            let origin = format!("http://{}/", listener.local_addr()?).parse()?;
            let directory = tempfile::tempdir()?;
            let mut recovery = ProgressRecovery::new(origin, directory.path())?;
            recovery.begin_built_in_visit(BuiltInVisit {
                document: 1,
                number: 3,
            })?;
            let mut file = pending();
            file.sample.position_seconds = 80.0;
            recovery
                .journal
                .persist(&Journal::with_pending(vec![file.clone()]))
                .await?;
            let server = tokio::task::spawn_blocking(move || -> Result<_> {
                let deadline = Instant::now() + Duration::from_secs(5);
                for index in 0..2 {
                    if background && index == 1 {
                        let (mut response, (line, _)) = next_request(&listener, deadline)?;
                        assert!(line.contains("/progress/episode/snapshot "));
                        reply_status(&mut response, "503 Service Unavailable", json!({}))?;
                    }
                    let (mut response, (line, _)) = next_request(&listener, deadline)?;
                    assert!(line.contains("/progress/episode/snapshot "));
                    reply(&mut response, snapshot_at(BASE_REVISION, 20.0))?;
                }
                let (mut response, (line, body)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("PUT "));
                assert_eq!(body["progress"]["position_seconds"], 80.0);
                reply(&mut response, checkpoint_response(SAVED_REVISION, 80.0))?;
                Ok(listener)
            });
            let (key, torrent) = (&file.key, &file.torrent_id);
            recovery
                .pin_built_in_baseline(key, torrent, None, &file.base_revision, || true)
                .await?;
            let recovered = recovery
                .recover_if_pending(key, torrent, None, || true)
                .await;
            if background {
                assert!(recovered.is_err());
                assert!(!recovery.saving_suspended(key));
                recovery
                    .recover_pending(&key.profile_id, None, || true)
                    .await?;
                assert_eq!(
                    recovery
                        .recover_pending(&key.profile_id, None, || true)
                        .await?,
                    0
                );
            }
            let listener = server.await??;
            assert!(recovered.is_err());
            assert_eq!(
                recovery.suspended_built_in_writer(&key.profile_id, 1),
                Some(3)
            );
            assert_eq!(recovery.suspended_built_in_writer(&key.profile_id, 2), None);
            assert_eq!(recovery.suspended_built_in_writer("other", 1), None);
            assert!(recovery.saving_suspended(key));
            assert!(!recovery.has_pending_final_save(key).await?);
            file.sample.position_seconds = 30.0;
            assert!(
                recovery
                    .save(key, torrent, None, file.sample, true, || true)
                    .await
                    .result
                    .is_err()
            );
            assert!(!recovery.has_pending_final_save(key).await?);
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn retrying_another_episode_preserves_the_active_watch_revision() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin = format!("http://{}/", listener.local_addr()?).parse()?;
        let directory = tempfile::tempdir()?;
        let active = pending();
        let mut outgoing = pending();
        outgoing.key.file_id = "outgoing".into();
        outgoing.base_revision = OUTGOING_REVISION.into();
        let server = tokio::task::spawn_blocking(move || -> Result<_> {
            let deadline = Instant::now() + Duration::from_secs(8);
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.contains("/progress/episode/snapshot "));
            reply(&mut response, snapshot_at(BASE_REVISION, 20.0))?;
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.contains("/progress/outgoing/snapshot "));
            reply(&mut response, snapshot_at(OUTGOING_REVISION, 17.0))?;
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains("/progress/outgoing "));
            reply(&mut response, saved_progress(SAVED_REVISION, 0.0, true))?;
            let (mut response, (line, body)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
            assert_eq!(body["expected_revision"], BASE_REVISION);
            reply_status(
                &mut response,
                "409 Conflict",
                json!({
                    "type": "tag:skunkie.github.io,2026:torrplay/problems/stale-progress-save",
                    "title": "Stale progress save", "status": 409,
                }),
            )
        });
        let mut recovery = ProgressRecovery::new(origin, directory.path())?;
        recovery
            .journal
            .persist(&Journal::with_pending(vec![outgoing]))
            .await?;
        recovery
            .pin_built_in_baseline(&active.key, &active.torrent_id, None, BASE_REVISION, || {
                true
            })
            .await?;
        assert_eq!(
            recovery
                .recover_pending(&active.key.profile_id, None, || true)
                .await?,
            0
        );
        assert!(
            recovery
                .save(
                    &active.key,
                    &active.torrent_id,
                    None,
                    active.sample,
                    false,
                    || true
                )
                .await
                .result
                .is_err()
        );
        assert!(recovery.saving_suspended(&active.key));
        server.await??;
        Ok(())
    }

    #[cfg(any(
        feature = "service-player",
        all(feature = "engine", target_os = "macos")
    ))]
    #[tokio::test]
    async fn revisiting_an_episode_can_save_again_and_canceling_keeps_the_previous_suspension()
    -> Result<()> {
        for remote in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            listener.set_nonblocking(true)?;
            let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
            let directory = tempfile::tempdir()?;
            let incoming = pending();
            let mut outgoing = incoming.key.clone();
            outgoing.file_id = "second-episode".into();
            let mut recovery = if remote {
                ProgressRecovery::for_remote(origin, Client::new(), directory.path(), || true).await
            } else {
                ProgressRecovery::new(origin, directory.path())?
            };
            recovery.report_remote_conflict(&incoming.key);
            assert!(recovery.saving_suspended(&incoming.key));
            recovery.active = Some(ActiveCheckpoint::confirmed(
                &outgoing,
                serde_json::from_value(snapshot_at(OUTGOING_REVISION, 6.0))?,
            ));

            let server = tokio::task::spawn_blocking(move || -> Result<()> {
                let deadline = Instant::now() + Duration::from_secs(8);
                for _ in 0..2 {
                    let (mut response, (line, _)) = next_request(&listener, deadline)?;
                    assert!(
                        line.starts_with("GET ") && line.contains("/progress/episode/snapshot ")
                    );
                    reply(&mut response, snapshot_at(COMPETING_REVISION, 42.0))?;
                }
                let (mut response, (line, body)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
                assert_eq!(body["expected_revision"], COMPETING_REVISION);
                reply(&mut response, checkpoint_response(SAVED_REVISION, 50.0))
            });
            let (key, torrent) = (&incoming.key, &incoming.torrent_id);

            let (canceled, outcome) = recovery
                .prepare_episode(key, torrent, None, false, || true)
                .await;
            outcome.result?;
            assert!(!canceled.recovery().saving_suspended(key));
            drop(canceled);
            assert!(recovery.saving_suspended(key));
            assert_eq!(recovery.conflict_reported(key), remote);
            assert_eq!(
                recovery.active.as_ref().map(|active| &active.key),
                Some(&outgoing)
            );

            let (handoff, outcome) = recovery
                .prepare_episode(key, torrent, None, false, || true)
                .await;
            let resumed = outcome
                .result
                .context("failed to prepare episode")?
                .context("missing committed progress")?;
            handoff.commit();
            assert_eq!(resumed.position_seconds, 42.0);
            assert!(!recovery.saving_suspended(key));
            let mut sample = incoming.sample;
            sample.position_seconds = 50.0;
            assert_eq!(
                recovery
                    .save(key, torrent, None, sample, false, || true)
                    .await
                    .result?
                    .position_seconds,
                50.0
            );
            server.await??;
        }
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
    async fn eof_after_a_save_failure_journals_before_network_recovery() -> Result<()> {
        use crate::player_session::{
            EpisodeNavigation, EpisodeOrder, FilePlayback, SessionAction, SessionControl,
            UnconfirmedProgress,
        };
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicBool;
        use tokio::sync::{mpsc, oneshot, watch};

        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let directory = tempfile::tempdir()?;
        let player = directory.path().join("player");
        fs::write(
            &player,
            "#!/bin/sh\nread -r url\nprintf '%s\\n' '{\"event\":\"position\",\"position\":17,\"duration\":100}' '{\"event\":\"completed\",\"position\":100,\"duration\":100}'\nwhile read -r cmd; do :; done\nprintf '%s\\n' '{\"event\":\"closed\",\"position\":100,\"duration\":100,\"completed\":true}'\n",
        )?;
        fs::set_permissions(&player, fs::Permissions::from_mode(0o700))?;
        let mut recovery =
            ProgressRecovery::for_remote(origin.clone(), Client::new(), directory.path(), || false)
                .await;
        let file = pending();
        let journal_path = recovery.journal.path().to_owned();
        let (written, eof_journaled) = oneshot::channel();
        let server = tokio::task::spawn_blocking(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(8);
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("GET ") && line.contains("/snapshot "));
            reply(&mut response, snapshot_at(BASE_REVISION, 17.0))?;
            let (lost, (line, body)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
            assert_eq!(body["progress"]["position_seconds"], 100.0);
            let journal = Journal::read(&journal_path)?;
            assert_eq!(journal.pending[0].sample.position_seconds, 100.0);
            written
                .send(())
                .map_err(|()| anyhow::anyhow!("the runner stopped"))?;
            drop(lost);
            let (lost, (line, retry)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT "));
            assert_eq!(retry, body);
            drop(lost);
            Ok(())
        });
        recovery
            .recover_watch(&file.key, &file.torrent_id, None, || true)
            .await
            .result?;
        let media = recovery.native_media_url(origin.clone())?;
        let companion = start_test_companion(&player, &origin).await?;
        let (request_close, action) = watch::channel(SessionAction::Play);
        let (_focus, focus) = mpsc::channel(1);
        let (ready, started) = oneshot::channel();
        let current = watch::channel(file.key.file_id.clone()).0;
        let (result, closing) = tokio::join!(
            companion.run(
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
                    action,
                    focus,
                    ready,
                    allow_startup_recovery: true,
                    unconfirmed: Arc::new(AtomicBool::new(true)),
                    authority: ProgressIdentity::default().authority(),
                },
            ),
            async {
                started.await??;
                eof_journaled.await?;
                request_close.send(SessionAction::Finish)?;
                Ok::<_, anyhow::Error>(())
            },
        );
        server.await??;
        closing?;
        assert!(result.is_err_and(|error| error.is::<UnconfirmedProgress>()));
        assert_eq!(
            recovery.journal.read().await?.pending[0]
                .sample
                .position_seconds,
            100.0
        );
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
    async fn an_open_player_retries_its_held_eof_sample_when_the_journal_becomes_writable()
    -> Result<()> {
        use crate::player_session::{
            EpisodeNavigation, EpisodeOrder, FilePlayback, SessionAction, SessionControl,
        };
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::{mpsc, oneshot, watch};

        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let directory = tempfile::tempdir()?;
        let player = directory.path().join("player");
        fs::write(
            &player,
            "#!/bin/sh\nread -r url\nprintf '%s\\n' '{\"event\":\"position\",\"position\":17,\"duration\":100}' '{\"event\":\"completed\",\"position\":100,\"duration\":100}'\nprintf '%s\\n' '{\"event\":\"position\",\"position\":31,\"duration\":100}'\nwhile read -r cmd; do :; done\nprintf '%s\\n' '{\"event\":\"closed\",\"position\":31,\"duration\":100,\"completed\":false}'\n",
        )?;
        fs::set_permissions(&player, fs::Permissions::from_mode(0o700))?;
        let mut recovery =
            ProgressRecovery::for_remote(origin.clone(), Client::new(), directory.path(), || false)
                .await;
        let file = pending();
        recovery.active = Some(ActiveCheckpoint::confirmed(
            &file.key,
            serde_json::from_value(snapshot_at(BASE_REVISION, 17.0))?,
        ));
        let journal_path = recovery.journal.path().to_owned();
        fs::create_dir_all(&journal_path)?;
        let (eof_committed, eof_saved) = oneshot::channel();
        let server = tokio::task::spawn_blocking(move || -> Result<_> {
            let deadline = Instant::now() + Duration::from_secs(20);
            let (mut response, (line, body)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
            assert_eq!(body["expected_revision"], BASE_REVISION);
            assert_eq!(body["progress"]["position_seconds"], 100.0);
            reply(&mut response, saved_progress(SAVED_REVISION, 0.0, true))?;
            eof_committed
                .send(())
                .map_err(|()| anyhow::anyhow!("the runner stopped"))?;
            let (mut response, (line, body)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
            assert_eq!(body["expected_revision"], SAVED_REVISION);
            assert_eq!(body["progress"]["position_seconds"], 31.0);
            assert_eq!(body["progress"]["viewed"], true);
            reply(&mut response, saved_progress(NEXT_REVISION, 31.0, true))
        });
        let unconfirmed = Arc::new(AtomicBool::new(false));
        let media = recovery.native_media_url(origin.clone())?;
        let companion = start_test_companion(&player, &origin).await?;
        let (request_close, action) = watch::channel(SessionAction::Play);
        let (_focus, focus) = mpsc::channel(1);
        let (ready, started) = oneshot::channel();
        let current = watch::channel(file.key.file_id.clone()).0;
        let (result, closing) = tokio::join!(
            companion.run(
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
                    action,
                    focus,
                    ready,
                    allow_startup_recovery: true,
                    unconfirmed: unconfirmed.clone(),
                    authority: ProgressIdentity::default().authority(),
                },
            ),
            async move {
                started.await??;
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !unconfirmed.load(Ordering::Acquire) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await?;
                fs::remove_dir(journal_path)?;
                tokio::time::timeout(Duration::from_secs(15), eof_saved).await??;
                tokio::time::timeout(Duration::from_secs(5), async {
                    while unconfirmed.load(Ordering::Acquire) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await?;
                request_close.send(SessionAction::Finish)?;
                Ok::<_, anyhow::Error>(())
            },
        );
        server.await??;
        closing?;
        result?;
        assert!(recovery.journal.read().await?.pending.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn local_torrplayer_resumes_saved_progress_when_recovery_cannot_write() -> Result<()> {
        for switching in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            listener.set_nonblocking(true)?;
            let origin = format!("http://{}/", listener.local_addr()?).parse()?;
            let directory = tempfile::tempdir()?;
            let file = pending();
            let server = tokio::task::spawn_blocking(move || -> Result<_> {
                let deadline = Instant::now() + Duration::from_secs(8);
                let (mut response, (line, _)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("GET ") && line.contains("/snapshot "));
                reply(&mut response, snapshot_at(BASE_REVISION, 42.0))?;
                let (mut response, (line, body)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
                assert_eq!(body["expected_revision"], BASE_REVISION);
                reply_status(
                    &mut response,
                    "503 Service Unavailable",
                    json!({"status": 503}),
                )?;
                let (mut response, (line, _)) = next_request(&listener, deadline)?;
                assert!(line.starts_with("GET ") && line.contains("/snapshot "));
                reply(&mut response, snapshot_at(BASE_REVISION, 42.0))?;
                Ok(listener)
            });
            let mut recovery = ProgressRecovery::new(origin, directory.path())?;
            recovery
                .journal
                .persist(&Journal::with_pending(vec![file.clone()]))
                .await?;
            let progress = if switching {
                let (handoff, outcome) = recovery
                    .prepare_episode(&file.key, &file.torrent_id, None, true, || true)
                    .await;
                let progress = outcome.result?;
                handoff.commit();
                progress
            } else {
                recovery
                    .resume(&file.key, &file.torrent_id, None, || true)
                    .await?
            };
            assert_eq!(
                progress
                    .context("committed progress was lost")?
                    .position_seconds,
                42.0
            );
            assert!(recovery.resume_unconfirmed(&file.key));
            assert!(recovery.has_pending_final_save(&file.key).await?);
            assert!(
                recovery
                    .save(
                        &file.key,
                        &file.torrent_id,
                        None,
                        file.sample,
                        false,
                        || true
                    )
                    .await
                    .result
                    .is_err()
            );
            let listener = server.await??;
            assert!(
                matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
            );
        }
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
    async fn remote_close_retains_the_final_position_before_waiting_on_network_recovery()
    -> Result<()> {
        use crate::player_session::{
            EpisodeNavigation, EpisodeOrder, FilePlayback, SessionAction, SessionControl,
            UnconfirmedProgress,
        };
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicBool;
        use tokio::sync::{mpsc, oneshot, watch};

        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let directory = tempfile::tempdir()?;
        let player = directory.path().join("player");
        fs::write(
            &player,
            "#!/bin/sh\nread -r url\nprintf '%s\\n' '{\"event\":\"position\",\"position\":17,\"duration\":100}'\nsleep 11\nprintf '%s\\n' '{\"event\":\"position\",\"position\":24,\"duration\":100}'\nprintf '%s\\n' '{\"event\":\"completed\",\"position\":100,\"duration\":100}' '{\"event\":\"position\",\"position\":30,\"duration\":100}'\nwhile read -r cmd; do :; done\nprintf '%s\\n' '{\"event\":\"closed\",\"position\":31,\"duration\":100,\"completed\":false}'\n",
        )?;
        fs::set_permissions(&player, fs::Permissions::from_mode(0o700))?;
        let client = Client::builder().timeout(Duration::from_secs(1)).build()?;
        let mut recovery =
            ProgressRecovery::for_remote(origin.clone(), client, directory.path(), || false).await;
        let file = pending();
        let journal_path = recovery.journal.path().to_owned();
        let (periodic_started, periodic_in_flight) = oneshot::channel();
        let server = tokio::task::spawn_blocking(move || -> Result<_> {
            let deadline = Instant::now() + Duration::from_secs(20);
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("GET ") && line.contains("/snapshot "));
            reply(&mut response, snapshot_at(BASE_REVISION, 17.0))?;
            let (blackholed, (line, body)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
            assert_eq!(body["progress"]["position_seconds"], 24.0);
            periodic_started
                .send(())
                .map_err(|()| anyhow::anyhow!("the runner stopped"))?;
            // A completion and replay arrived while the periodic PUT was stalled.
            // First commit EOF without waiting on a recovery read, then save the
            // replay position with the viewed flag set.
            let (mut response, (line, body)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
            assert_eq!(body["progress"]["position_seconds"], 100.0);
            let journal = Journal::read(&journal_path)?;
            assert_eq!(journal.pending[0].sample.position_seconds, 100.0);
            reply(&mut response, saved_progress(SAVED_REVISION, 0.0, true))?;

            let (lost, (line, body)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
            assert_eq!(body["progress"]["position_seconds"], 31.0);
            assert_eq!(body["progress"]["viewed"], true);
            drop(blackholed);
            let journal = Journal::read(&journal_path)?;
            assert_eq!(journal.pending[0].sample.position_seconds, 31.0);
            drop(lost);
            let (lost, (line, retry)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT "));
            assert_eq!(retry, body);
            drop(lost);
            Ok(listener)
        });
        recovery
            .recover_watch(&file.key, &file.torrent_id, None, || true)
            .await
            .result?;
        let media = recovery.native_media_url(origin.clone())?;
        let companion = start_test_companion(&player, &origin).await?;
        let (request_close, action) = watch::channel(SessionAction::Play);
        let (_focus, focus) = mpsc::channel(1);
        let (ready, started) = oneshot::channel();
        let current = watch::channel(file.key.file_id.clone()).0;
        let (result, closing) = tokio::join!(
            companion.run(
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
                    action,
                    focus,
                    ready,
                    allow_startup_recovery: true,
                    unconfirmed: Arc::new(AtomicBool::new(false)),
                    authority: ProgressIdentity::default().authority(),
                },
            ),
            async {
                started.await??;
                periodic_in_flight.await?;
                request_close.send(SessionAction::Finish)?;
                Ok::<_, anyhow::Error>(())
            },
        );
        closing?;
        assert!(result.is_err_and(|error| error.is::<UnconfirmedProgress>()));
        assert_eq!(
            recovery.journal.read().await?.pending[0]
                .sample
                .position_seconds,
            31.0
        );
        server.await??;
        Ok(())
    }

    #[tokio::test]
    async fn a_stale_save_suspends_only_the_current_built_in_watch_visit() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let origin: Url = format!("http://{}/", listener.local_addr()?).parse()?;
        let fixture = pending();
        let key = fixture.key;
        let torrent_id = fixture.torrent_id;
        let directory = tempfile::tempdir()?;
        let server = tokio::task::spawn_blocking(move || -> Result<_> {
            let deadline = Instant::now() + Duration::from_secs(8);
            let (mut response, (line, _)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("GET ") && line.contains("/snapshot "));
            reply(&mut response, snapshot_at(BASE_REVISION, 2.0))?;
            let (mut response, (line, body)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
            assert_eq!(body["expected_revision"], BASE_REVISION);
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
            reply(&mut response, snapshot_at(COMPETING_REVISION, 35.0))?;
            let (mut response, (line, body)) = next_request(&listener, deadline)?;
            assert!(line.starts_with("PUT ") && line.contains("/progress/episode "));
            assert_eq!(body["expected_revision"], COMPETING_REVISION);
            reply(&mut response, checkpoint_response(SAVED_REVISION, 20.0))?;
            Ok(listener)
        });
        let mut recovery = ProgressRecovery::new(origin, directory.path())?;
        let first = BuiltInVisit {
            document: 7,
            number: 10,
        };
        recovery.begin_built_in_visit(first)?;
        recovery
            .recover_watch(&key, &torrent_id, None, || true)
            .await
            .result?;
        let sample = ProgressUpdate {
            position_seconds: 20.0,
            duration_seconds: 100.0,
            viewed: false,
        };
        assert!(
            recovery
                .save(&key, &torrent_id, None, sample.clone(), false, || true)
                .await
                .result
                .is_err()
        );
        assert!(recovery.saving_suspended(&key));
        assert!(recovery.journal.read().await?.pending.is_empty());
        for terminal in [false, true] {
            recovery.begin_built_in_visit(first)?;
            assert!(
                recovery
                    .save(&key, &torrent_id, None, sample.clone(), terminal, || true)
                    .await
                    .result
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
                .await
                .result?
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
