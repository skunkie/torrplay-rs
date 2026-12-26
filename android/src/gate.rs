// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

//! The raw API is never mounted on the private Android listener. A media URL
//! identifies one previously authorized request, not a client-supplied URI.
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::grant_deadline::GrantDeadline;
use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Request},
    http::{HeaderValue, Method, StatusCode, Uri, header::*},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const ORIGIN_VALUE: &str = "https://tauri.localhost";
const SECRET: &str = "x-torrplay-bridge";
const ISSUE: &str = "x-torrplay-grant";
const MEDIA: &str = "/android-media/";
const LIMIT: usize = 16;

pub fn nonce() -> anyhow::Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

// Count actual GETs, including a pending open. URLs and idle players never
// admit background work by themselves. Body cancellation drops the lease.
#[derive(Default)]
struct Demand {
    readers: Mutex<HashMap<String, usize>>,
    applied: tokio::sync::watch::Sender<Option<HashSet<String>>>,
}

impl Demand {
    // Serialize the JNI fence with final revision checks and publication.
    fn fence(&self, close: impl FnOnce() -> u64) -> u64 {
        let _guard = self
            .readers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.applied.send_replace(Some(HashSet::new()));
        close()
    }

    fn admit(&self, ids: Option<&HashSet<String>>, open: impl FnOnce() -> bool) -> bool {
        let readers = self
            .readers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ids.is_some_and(|ids| {
            readers.len() != ids.len() || !readers.keys().all(|id| ids.contains(id))
        }) || !open()
        {
            return false;
        }
        self.applied.send_replace(ids.cloned());
        true
    }

    fn ids(&self) -> HashSet<String> {
        self.readers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }
}

struct ReadLease {
    id: String,
    demand: Arc<Demand>,
    changed: Arc<tokio::sync::Notify>,
}

impl Drop for ReadLease {
    fn drop(&mut self) {
        let mut readers = self
            .demand
            .readers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(n) = readers.get_mut(&self.id) {
            *n -= 1;
            if *n == 0 {
                readers.remove(&self.id);
                self.changed.notify_one();
            }
        }
    }
}

#[derive(Clone)]
struct Grant {
    target: Uri,
    authorization: Option<HeaderValue>,
    external: bool,
    subtitle: bool,
    expires: GrantDeadline,
    stop: CancellationToken,
}

struct BuiltIn {
    subtitle: Option<(String, CancellationToken)>,
    id: String,
    video: String,
    stop: CancellationToken,
}

#[derive(Clone)]
pub struct Gate {
    secret: HeaderValue,
    pub engine: Option<Arc<torrplay_engine::LibrqbitEngine>>,
    pub(crate) lan: Arc<crate::lan::Listener>,
    pub(crate) app: Arc<std::sync::OnceLock<std::sync::Weak<torrplay::PrivateApp>>>,
    transfers: Arc<tokio::sync::Mutex<Transfers>>,
    changed: Arc<tokio::sync::Notify>,
    built_in: Arc<Mutex<Option<BuiltIn>>>,
    demand: Arc<Demand>,
    hidden_listener: Arc<AtomicBool>,
    foreground: Arc<Mutex<Option<(String, CancellationToken)>>>,
    pending_media: Arc<Mutex<HashSet<String>>>,
    grants: Arc<Mutex<HashMap<String, Grant>>>,
}

impl std::fmt::Debug for Gate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Android loopback policy")
    }
}

impl torrplay::MobileServices for Gate {
    fn backup_headroom_mib(&self) -> Option<usize> {
        self.lan
            .services
            .get()
            .and_then(|services| services.backup_headroom_mib())
    }
    fn permitted(&self) -> bool {
        self.lan
            .services
            .get()
            .is_none_or(|service| service.permitted())
    }
    fn multicast(&self, acquire: bool) -> bool {
        self.lan
            .services
            .get()
            .is_some_and(|services| services.multicast(acquire))
    }
    fn revoke_media_grants(&self) {
        self.clear();
    }
    fn reset_checkpoints(&self) {
        if let Some(services) = self.lan.services.get() {
            services.reset_checkpoints();
        }
    }
    fn library_replaced(&self, remote: bool) {
        if let Some(services) = self.lan.services.get() {
            services.library_replaced(remote);
        }
    }
}

impl torrplay::PrivateApi for Gate {
    fn platform(&self) -> torrplay::Platform {
        torrplay::Platform::Android(Arc::new(self.clone()))
    }

    fn bind_app(&self, app: std::sync::Weak<torrplay::PrivateApp>) {
        let _ = self.lan.runtime.set(tokio::runtime::Handle::current());
        let _ = self.app.set(app);
    }

    fn shutdown(&self) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(self.lan.shutdown())
    }

    fn protect(&self, api: Router) -> Router {
        // Keep local administration available even if all public slots are occupied.
        let api = self.with_mobile_policy(api, Arc::new(tokio::sync::Semaphore::new(4)));
        let gate = self.clone();
        Router::new().fallback(move |request: Request| {
            let gate = gate.clone();
            let api = api.clone();
            async move {
                gate.handle(api, request)
                    .await
                    .unwrap_or_else(IntoResponse::into_response)
            }
        })
    }
}

#[derive(Default)]
struct Transfers {
    revision: u64,
    session: String,
    members: HashSet<String>,
    // GET updates observed membership. Only a successful PUT confirms
    // the actual peer policy, which can exclude a moving member.
    applied_downloads: Option<(String, HashSet<String>)>,
}

impl Transfers {
    fn downloads_changed(&self, session: &str, allowed: &HashSet<String>) -> bool {
        self.applied_downloads
            .as_ref()
            .is_none_or(|(owner, applied)| owner != session || applied != allowed)
    }

    fn reconcile(
        &mut self,
        session: &str,
        records: Vec<(String, bool)>,
        incomplete: impl Fn(&str) -> bool,
    ) -> HashSet<String> {
        if self.session != session {
            self.members.clear();
            self.session = session.to_owned();
        }
        let mut allowed = HashSet::new();
        let mut retained = HashSet::new();
        for (id, moving) in records {
            if moving {
                if self.members.contains(&id) && incomplete(&id) {
                    retained.insert(id);
                }
            } else if incomplete(&id) {
                allowed.insert(id.clone());
                retained.insert(id);
            }
        }
        self.members = retained;
        allowed
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_org_torrplay_android_BackendService_listenerPolicy(
    _: jni::JNIEnv,
    _: jni::objects::JObject,
    hidden: jni::sys::jboolean,
) -> jni::sys::jboolean {
    let gate = crate::lan::GATE
        .lock()
        .ok()
        .and_then(|g| g.as_ref()?.upgrade());
    gate.is_some_and(|g| g.listener_policy(hidden != 0)).into()
}

impl Gate {
    // Only a hidden library depends on a live listener. Serialize this
    // handoff with failure of that exact generation in the accept loop.
    pub(crate) fn listener_policy(&self, hidden: bool) -> bool {
        self.lan.while_active(|| {
            self.hidden_listener.store(hidden, Ordering::Release);
            true
        })
    }

    // Called under the listener state lock before spawning the accept loop.
    // A visible activity already owns the library and supplies revision zero.
    pub(crate) fn admit_listener(&self, prepared_revision: u64) -> bool {
        let hidden = prepared_revision != 0;
        if hidden
            && !self.demand.admit(None, || {
                self.engine
                    .as_ref()
                    .is_some_and(|engine| engine.admit_library(prepared_revision))
            })
        {
            return false;
        }
        self.hidden_listener.store(hidden, Ordering::Release);
        true
    }

    pub(crate) fn listener_failed(&self) {
        if self.hidden_listener.swap(false, Ordering::AcqRel) {
            self.fence_network();
        }
        self.changed.notify_one();
    }

    pub(crate) fn mobile(&self, api: Router) -> Router {
        let slots = self
            .lan
            .slots
            .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(16)))
            .clone();
        self.with_mobile_policy(api, slots)
    }

    fn with_mobile_policy(&self, api: Router, slots: Arc<tokio::sync::Semaphore>) -> Router {
        let password = self.clone();
        let tokens = self.clone();
        api.layer(axum::Extension(torrplay::MobileFileLists))
            .layer(axum::Extension(torrplay::MediaRevocation {
                password: Arc::new(move || password.clear()),
                tokens: Arc::new(move || tokens.retain_authorized(|auth| tokens.authorized(auth))),
            }))
            .layer(axum::Extension(torrplay::MutationBudget {
                slots,
                tasks: self.lan.tasks.clone(),
                changed: self.changed.clone(),
            }))
    }

    // This route is reachable only with the service secret. Never send
    // torrent IDs, credentials or titles to the notification.
    async fn transfer_request(&self, req: Request) -> Result<Response, StatusCode> {
        let denied = StatusCode::FORBIDDEN;
        let unavailable = StatusCode::SERVICE_UNAVAILABLE;
        let engine = self.engine.as_ref().ok_or(denied)?;
        let headers = req.headers().clone();
        let header = |key: &'static str| headers.get(key).and_then(|h| h.to_str().ok());
        if req.method() == Method::GET && header("x-torrplay-wait").is_some() {
            let app = self
                .app
                .get()
                .and_then(|w| w.upgrade())
                .ok_or(unavailable)?;
            let changed = self.changed.notified();
            // A completed member drops out of the next wait even if the
            // service is currently blocked and cannot replace its policy.
            let admitted = self.transfers.lock().await.members.clone();
            // Subscribe before the next snapshot. The timer covers rate updates
            // and missed events, including a handle replaced during a swap.
            tokio::select! {
                () = changed => (),
                () = app.disk_transition_changed() => (),
                () = engine.disk_activity_changed(&admitted) => (),
                () = tokio::time::sleep(Duration::from_secs(2)) => (),
            }
        }
        let mut state = self.transfers.lock().await;
        if req.method() != Method::GET {
            let revision = header("x-torrplay-revision")
                .and_then(|v| v.parse::<u64>().ok())
                .ok_or(denied)?;
            // Do not resume private or shared transfers while a retired
            // listener still owns pins. Stop can supersede this request
            // during the wait, so validate the revision afterwards.
            tokio::time::timeout(Duration::from_secs(5), self.lan.await_retirement())
                .await
                .map_err(|_| unavailable)?;
            if revision <= state.revision || !engine.network_revision_current(revision) {
                return Err(StatusCode::CONFLICT);
            }
            // Block new opens before sampling readers or pausing any owner.
            self.demand.fence(|| 0);
            state.revision = revision;
            state.applied_downloads = None;
        }
        if let Some(session) = header("x-torrplay-downloads") {
            if !matches!(*req.method(), Method::GET | Method::PUT) {
                return Err(denied);
            }
            let app = self
                .app
                .get()
                .and_then(|w| w.upgrade())
                .ok_or(unavailable)?;
            let mut records = app.disk_download_candidates();
            let mut enabled = records.is_some();
            let mut allowed = state.reconcile(session, records.unwrap_or_default(), |id| {
                engine.needs_disk_data(id)
            });
            let streams = self.demand.ids();
            let changed = if !streams.is_empty() {
                if req.method() == Method::PUT {
                    if !engine
                        .prepare_streams(state.revision, &streams)
                        .await
                        .map_err(|_| unavailable)?
                    {
                        return Err(StatusCode::CONFLICT);
                    }
                    let admitted = self.demand.admit(Some(&streams), || {
                        engine.admit_streams(state.revision, &streams)
                    });
                    // Cancellation during staging leaves the fence closed.
                    // The observer reconciles the new set on the next poll.
                    self.changed.notify_one();
                    !admitted
                } else {
                    self.demand.applied.borrow().as_ref() != Some(&streams)
                }
            } else if req.method() == Method::PUT {
                let revision = state.revision;
                let mut interrupted = false;
                // One bounded retry. Interrupted or stale snapshots never
                // open the gate, even if their individual resumes succeeded.
                for attempt in 0..=1 {
                    if !engine
                        .prepare_downloads(revision, &allowed)
                        .await
                        .map_err(|_| unavailable)?
                    {
                        return Err(StatusCode::CONFLICT);
                    }
                    if app
                        .confirm_disk_downloads(|fresh| {
                            enabled = fresh.is_some();
                            let latest =
                                state.reconcile(session, fresh.unwrap_or_default(), |id| {
                                    engine.needs_disk_data(id)
                                });
                            if latest != allowed {
                                return false;
                            }
                            interrupted = true;
                            self.demand.admit(Some(&HashSet::new()), || {
                                interrupted = false;
                                engine.admit_downloads(revision, &latest)
                            })
                        })
                        .await
                    {
                        break;
                    }
                    if !engine.network_revision_current(revision) {
                        return Err(StatusCode::CONFLICT);
                    }
                    if interrupted || !self.demand.ids().is_empty() {
                        interrupted = true;
                        break;
                    }
                    if attempt == 1 {
                        return Err(unavailable);
                    }
                    records = app.disk_download_candidates();
                    allowed = state.reconcile(session, records.unwrap_or_default(), |id| {
                        engine.needs_disk_data(id)
                    });
                }
                if !interrupted {
                    state.applied_downloads = Some((session.to_owned(), allowed));
                }
                // Rebind a pending observer to the handles just resumed.
                self.changed.notify_one();
                interrupted
            } else {
                state.downloads_changed(session, &allowed)
            };
            let revision = state.revision;
            let (down, up) = engine.transfer_rates().map_err(|_| unavailable)?;
            let streaming_torrents = engine
                .playback()
                .ok_or(unavailable)?
                .streaming_torrents()
                .map_err(|_| unavailable)?;
            return Ok(format!(
                r#"{{"enabled":{enabled},"streaming_torrents":{streaming_torrents},"revision":{revision},"policy_changed":{changed},"down":{down},"up":{up}}}"#
            )
            .into_response());
        }
        let restore = match *req.method() {
            Method::PUT => {
                if header("x-torrplay-preserve").is_none() {
                    self.clear();
                }
                false
            }
            // Restore needs to register replacement handles but must not
            // reopen network work while the document provider is active.
            Method::DELETE if header("x-torrplay-preserve").is_some() => {
                engine.restore_transfers().await.map_err(|_| unavailable)?;
                return Ok(StatusCode::NO_CONTENT.into_response());
            }
            Method::DELETE => true,
            _ => return Err(denied),
        };
        if !engine
            .prepare_library(state.revision, restore)
            .await
            .map_err(|_| unavailable)?
        {
            return Err(StatusCode::CONFLICT);
        }
        if restore
            && header("x-torrplay-stage-library").is_none()
            && !self
                .demand
                .admit(None, || engine.admit_library(state.revision))
        {
            return Err(StatusCode::CONFLICT);
        }
        Ok(StatusCode::NO_CONTENT.into_response())
    }

    #[cfg(test)]
    pub fn library_admitted(&self) -> bool {
        self.demand.applied.borrow().is_none()
    }

    pub fn new(secret: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(secret.len() == 64, "invalid bridge credential");
        let mut secret = HeaderValue::from_str(secret)?;
        secret.set_sensitive(true);
        Ok(Self {
            secret,
            engine: None,
            lan: Default::default(),
            app: Default::default(),
            changed: Default::default(),
            transfers: Default::default(),
            built_in: Default::default(),
            demand: Default::default(),
            hidden_listener: Default::default(),
            foreground: Default::default(),
            pending_media: Default::default(),
            grants: Default::default(),
        })
    }

    // Native code must know the key even if the HEAD reply is lost.
    pub fn prepare_media(&self) -> Option<String> {
        let mut pending = self.pending_media.lock().ok()?;
        if pending.len() >= LIMIT {
            return None;
        }
        let key = nonce().ok()?;
        pending.insert(key.clone());
        Some(key)
    }

    pub fn revoke_media(&self, key: &str) {
        if let Ok(mut pending) = self.pending_media.lock() {
            pending.remove(key);
        }
        if let Ok(mut grants) = self.grants.lock()
            && let Some(grant) = grants.remove(key)
        {
            grant.stop.cancel();
        }
    }

    pub fn revoke_credential(&self, credential: &str) {
        self.retain_authorized(|auth| auth.is_none_or(|v| v.as_bytes() != credential.as_bytes()));
    }

    pub fn fence_network(&self) -> u64 {
        self.demand.fence(|| {
            self.engine
                .as_ref()
                .map_or(0, |engine| engine.fence_network())
        })
    }

    async fn read_lease(
        &self,
        path: &str,
        stop: &CancellationToken,
    ) -> Result<ReadLease, StatusCode> {
        let id = path
            .split('/')
            .nth(4)
            .ok_or(StatusCode::FORBIDDEN)?
            .to_owned();
        let mut applied = self.demand.applied.subscribe();
        let lease = ReadLease {
            id,
            demand: self.demand.clone(),
            changed: self.changed.clone(),
        };
        {
            let mut readers = self
                .demand
                .readers
                .lock()
                .map_err(|_| StatusCode::FORBIDDEN)?;
            let n = readers.entry(lease.id.clone()).or_default();
            *n += 1;
            if *n == 1 {
                self.changed.notify_one();
            }
        }
        tokio::select! {
            biased;
            () = stop.cancelled() => return Err(StatusCode::FORBIDDEN),
            () = tokio::time::sleep(Duration::from_secs(15)) => return Err(StatusCode::SERVICE_UNAVAILABLE),
            result = applied.wait_for(|policy|policy.as_ref().is_none_or(|ids|ids.contains(&lease.id))) => {
                drop(result.map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?);
            }
        }
        Ok(lease)
    }

    pub fn foreground_session(&self, id: String, reserve: bool) -> bool {
        let Ok(mut active) = self.foreground.lock() else {
            return false;
        };
        if reserve {
            if let Some((owner, _)) = active.as_ref() {
                return owner == &id;
            }
            *active = Some((id, CancellationToken::new()));
        } else {
            if !active.as_ref().is_some_and(|(owner, _)| owner == &id) {
                return false;
            }
            if let Some((_, token)) = active.take() {
                token.cancel();
            }
        }
        true
    }

    // A watch owns both the video and any selected sidecar. Invalidate
    // the parent before a pending HEAD can publish its child grant.
    pub fn built_in_session(&self, id: String, video: String) -> bool {
        let Ok(mut watch) = self.built_in.lock() else {
            return false;
        };
        if video.is_empty() {
            if !id.is_empty() && !watch.as_ref().is_some_and(|w| w.id == id) {
                return false;
            }
        } else if id.is_empty() || !content_path(&video) {
            return false;
        }
        if let Some(old) = watch.take() {
            old.stop.cancel();
        }
        if !video.is_empty() {
            *watch = Some(BuiltIn {
                subtitle: None,
                id,
                video,
                stop: CancellationToken::new(),
            });
        }
        true
    }

    // Reserve on the service main thread before either HTTP lookup. A
    // canceled selection cannot issue a late grant for the same video.
    pub fn subtitle_session(&self, owner: &str, selection: String, open: bool) -> bool {
        if selection.is_empty() || selection.len() > 64 {
            return false;
        }
        let Ok(mut watch) = self.built_in.lock() else {
            return false;
        };
        let Some(watch) = watch.as_mut().filter(|w| w.id == owner) else {
            return false;
        };
        if !open
            && !watch
                .subtitle
                .as_ref()
                .is_some_and(|(id, _)| id == &selection)
        {
            return false;
        }
        if let Some((_, old)) = watch.subtitle.take() {
            old.cancel();
        }
        if open {
            watch.subtitle = Some((selection, watch.stop.child_token()));
        }
        true
    }

    fn authorized(&self, authorization: Option<&HeaderValue>) -> bool {
        let Some(binding) = self.app.get() else {
            return true;
        };
        binding.upgrade().is_some_and(|app| {
            app.media_credential_valid(
                authorization
                    .and_then(|a| a.to_str().ok())
                    .and_then(|s| s.strip_prefix("Bearer ")),
            )
        })
    }

    fn retain_authorized(&self, valid: impl Fn(Option<&HeaderValue>) -> bool) {
        if let Ok(mut grants) = self.grants.lock() {
            grants.retain(|_, grant| {
                if valid(grant.authorization.as_ref()) {
                    return true;
                }
                grant.stop.cancel();
                false
            });
        }
    }

    pub fn clear(&self) {
        if let Ok(mut pending) = self.pending_media.lock() {
            pending.clear();
        }
        self.built_in_session(String::new(), String::new());
        if let Ok(mut grants) = self.grants.lock() {
            for (_, grant) in grants.drain() {
                grant.stop.cancel();
            }
        }
    }

    async fn handle(&self, api: Router, mut req: Request) -> Result<Response, StatusCode> {
        let denied = StatusCode::FORBIDDEN;
        let trusted = req.headers_mut().remove(SECRET).as_ref() == Some(&self.secret);
        if let Some(key) = req.uri().path().strip_prefix(MEDIA).map(str::to_owned) {
            if req.uri().query().is_some() {
                return Err(denied);
            }
            let grant = {
                let mut grants = self.grants.lock().map_err(|_| denied)?;
                if trusted && req.method() == Method::DELETE {
                    if let Some(g) = grants.remove(&key) {
                        g.stop.cancel();
                    }
                    return Ok(StatusCode::NO_CONTENT.into_response());
                }
                grants
                    .get(&key)
                    .filter(|g| !g.stop.is_cancelled() && !g.expires.expired())
                    .cloned()
                    .ok_or(denied)?
            };
            if req.headers().get_all(ORIGIN).iter().count() > 1 {
                return Err(denied);
            }
            let origin = req.headers().get(ORIGIN);
            if grant.external {
                if origin.is_some() {
                    return Err(denied);
                }
            } else if !origin.is_some_and(|v| v == ORIGIN_VALUE) {
                return Err(denied);
            }
            if !grant.external && req.method() == Method::OPTIONS {
                let requested = req
                    .headers()
                    .get(ACCESS_CONTROL_REQUEST_METHOD)
                    .ok_or(denied)?;
                if requested != "GET" && requested != "HEAD" {
                    return Err(denied);
                }
                for value in req.headers().get_all(ACCESS_CONTROL_REQUEST_HEADERS) {
                    let value = value.to_str().map_err(|_| denied)?;
                    if !value.split(',').all(|h| {
                        matches!(
                            h.trim().to_ascii_lowercase().as_str(),
                            "range"
                                | "if-range"
                                | "if-match"
                                | "if-none-match"
                                | "if-modified-since"
                                | "if-unmodified-since"
                        )
                    }) {
                        return Err(denied);
                    }
                }
                let mut response = StatusCode::NO_CONTENT.into_response();
                cors(&mut response);
                response.headers_mut().insert(
                    ACCESS_CONTROL_ALLOW_METHODS,
                    HeaderValue::from_static("GET, HEAD"),
                );
                response.headers_mut().insert(ACCESS_CONTROL_ALLOW_HEADERS, HeaderValue::from_static("range, if-range, if-match, if-none-match, if-modified-since, if-unmodified-since"));
                return Ok(response);
            }
            if req.method() != Method::GET && req.method() != Method::HEAD {
                return Err(denied);
            }
            *req.uri_mut() = grant.target;
            req.headers_mut().remove(AUTHORIZATION);
            if let Some(value) = grant.authorization {
                req.headers_mut().insert(AUTHORIZATION, value);
            }
            let lease = if grant.external && req.method() == Method::GET {
                // Validate authorization, state, conditions and ranges without
                // waking the engine for a rejected request.
                let mut probe = Request::new(Body::empty());
                *probe.method_mut() = Method::HEAD;
                *probe.uri_mut() = req.uri().clone();
                *probe.headers_mut() = req.headers().clone();
                // Passwordless access requires the actual peer address on
                // both the validation request and the subsequent GET.
                if let Some(peer) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
                    probe.extensions_mut().insert(*peer);
                }
                let response = tokio::select! {
                    biased;
                    _ = grant.stop.cancelled() => return Err(denied),
                    () = grant.expires.wait() => return Err(denied),
                    response = api.clone().oneshot(probe) => response.map_err(|_| denied)?,
                };
                if !response.status().is_success() {
                    if response.status() == StatusCode::UNAUTHORIZED {
                        grant.stop.cancel();
                    }
                    if response.status() == StatusCode::CONFLICT
                        || response.status() == StatusCode::NOT_FOUND
                    {
                        grant.stop.cancel();
                    }
                    let mut response = response;
                    response.headers_mut().remove(CONTENT_LENGTH);
                    return Ok(response);
                }
                Some(tokio::select! {
                    biased;
                    () = grant.expires.wait() => return Err(denied),
                    lease = self.read_lease(req.uri().path(), &grant.stop) => lease?,
                })
            } else {
                None
            };
            let response = tokio::select! {
                biased;
                () = grant.stop.cancelled() => return Err(denied),
                () = grant.expires.wait() => return Err(denied),
                response = api.oneshot(req) => response.map_err(|_| denied)?,
            };
            if grant.expires.expired() {
                return Err(denied);
            }
            if response.status() == StatusCode::UNAUTHORIZED {
                grant.stop.cancel();
            }
            if grant.subtitle && response.status().is_success() && !within_subtitle_limit(&response)
            {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            let (parts, body) = response.into_parts();
            let mut response = Response::from_parts(
                parts,
                revocable_body(body, lease, grant.stop, grant.expires),
            );
            if !grant.external {
                cors(&mut response);
            }
            response
                .headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
            return Ok(response);
        }
        if !trusted {
            return Err(denied);
        }
        if req.uri().path() == "/android-transfers" {
            return Box::pin(self.transfer_request(req)).await;
        }
        let Some(kind) = req.headers_mut().remove(ISSUE) else {
            let caller = req.headers().get(AUTHORIZATION).cloned();
            let response = api.oneshot(req).await.map_err(|_| denied)?;
            if response.status() == StatusCode::UNAUTHORIZED {
                self.retain_authorized(|auth| auth != caller.as_ref());
            }
            return Ok(response);
        };
        let ticket = req.headers_mut().remove("x-torrplay-ticket");
        let uri = req.uri().clone();
        if req.method() != Method::HEAD
            || !content_path(uri.path())
            || uri.query().is_some()
            || !matches!(kind.as_bytes(), b"external" | b"video" | b"subtitle")
        {
            return Err(denied);
        }
        let owner = req
            .headers_mut()
            .remove("x-torrplay-session")
            .ok_or(denied)?;
        let stop = if kind == "external" {
            self.foreground
                .lock()
                .map_err(|_| denied)?
                .as_ref()
                .filter(|(id, _)| owner.as_bytes() == id.as_bytes())
                .ok_or(denied)?
                .1
                .child_token()
        } else {
            let watch = self.built_in.lock().map_err(|_| denied)?;
            let watch = watch
                .as_ref()
                .filter(|w| owner.as_bytes() == w.id.as_bytes())
                .ok_or(denied)?;
            if kind == "video" && watch.video != uri.path()
                || kind == "subtitle"
                    && (watch.video == uri.path()
                        || watch.video.split_once("/files/").map(|x| x.0)
                            != uri.path().split_once("/files/").map(|x| x.0))
            {
                return Err(denied);
            }
            if kind == "subtitle" {
                let selection = req
                    .headers_mut()
                    .remove("x-torrplay-selection")
                    .ok_or(denied)?;
                watch
                    .subtitle
                    .as_ref()
                    .filter(|(id, _)| selection.as_bytes() == id.as_bytes())
                    .ok_or(denied)?
                    .1
                    .child_token()
            } else {
                watch.stop.child_token()
            }
        };
        let authorization = req.headers().get(AUTHORIZATION).cloned();
        let response = tokio::select! {
            biased;
            _ = stop.cancelled() => return Err(denied),
            response = api.oneshot(req) => response.map_err(|_| denied)?,
        };
        if !response.status().is_success() {
            return Ok(response);
        }
        if kind == "subtitle" && !within_subtitle_limit(&response) {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        // Lock grants before consuming the ticket. Concurrent cancellation
        // either invalidates the ticket or removes the newly published key.
        let mut grants = self.grants.lock().map_err(|_| denied)?;
        let key = if kind == "external" {
            let ticket = ticket
                .as_ref()
                .and_then(|v| v.to_str().ok())
                .ok_or(denied)?;
            self.pending_media
                .lock()
                .map_err(|_| denied)?
                .take(ticket)
                .ok_or(denied)?
        } else {
            nonce().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        };

        if stop.is_cancelled() || !self.authorized(authorization.as_ref()) {
            return Err(denied);
        }
        grants.retain(|_, v| !v.stop.is_cancelled() && !v.expires.expired());
        // Leave room for built-in video and subtitles even after repeated launches.
        if kind == "external" && grants.values().filter(|g| g.external).count() >= LIMIT - 2
            || grants.len() >= LIMIT
        {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        grants.insert(
            key.clone(),
            Grant {
                target: uri,
                authorization,
                external: kind == "external",
                subtitle: kind == "subtitle",
                expires: GrantDeadline::after(Duration::from_secs(86_400))
                    .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?,
                stop,
            },
        );
        let mut result = StatusCode::NO_CONTENT.into_response();
        result
            .headers_mut()
            .insert(ISSUE, HeaderValue::from_str(&key).map_err(|_| denied)?);
        Ok(result)
    }
}

// Hyper can stop polling the body indefinitely while the socket is full.
// Give cancellation its own wakeup and release the reader even in that case.
// The body still pulls exactly one chunk on demand, without a relay buffer.
fn revocable_body(
    body: Body,
    lease: Option<ReadLease>,
    stop: CancellationToken,
    expires: GrantDeadline,
) -> Body {
    let source = Arc::new(Mutex::new(Some((body.into_data_stream(), lease))));
    let weak = Arc::downgrade(&source);
    let deadline = expires.clone();
    let cancelled = stop.clone();
    let release = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        tokio::select! {
            () = cancelled.cancelled() => (),
            () = deadline.wait() => (),
        }
        if let Some(source) = weak.upgrade() {
            let reader = source
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            drop(reader);
        }
    }));
    let admission = expires.clone();
    let stream = futures_util::stream::poll_fn(move |cx| {
        if admission.expired() {
            return std::task::Poll::Ready(None);
        }
        let _owner = &release;
        let mut reader = source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match reader.as_mut() {
            Some((stream, _)) => stream.poll_next_unpin(cx),
            None => std::task::Poll::Ready(None),
        }
    });
    Body::from_stream(stream.take_until(async move {
        tokio::select! {
            () = stop.cancelled() => (),
            () = expires.wait() => (),
        }
    }))
}

fn within_subtitle_limit(response: &Response) -> bool {
    response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
        .is_some_and(|size| size <= 16 * 1024 * 1024)
}

fn content_path(path: &str) -> bool {
    let parts: Vec<_> = path.split('/').collect();
    matches!(parts.as_slice(), ["","api","v1","torrents",torrent,"files",file,"content"]
        if [torrent,file].iter().all(|id| !id.is_empty() && id.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'_'||b==b'-')))
}

fn cors(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(
        ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static(ORIGIN_VALUE),
    );
    headers.append(VARY, HeaderValue::from_static("Origin"));
    headers.insert(
        ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Content-Range, Accept-Ranges, ETag"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::request::Builder;
    use torrplay::PrivateApi;

    #[tokio::test]
    async fn revocation_releases_a_reader_while_the_client_stops_reading() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let released = CancellationToken::new();
        let stop = CancellationToken::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let release = released.clone();
        let revoked = stop.clone();
        let app = Router::new().fallback(move || {
            let reader = release.clone().drop_guard();
            let stop = revoked.clone();
            async move {
                let chunks = futures_util::stream::repeat_with(move || {
                    let _reader = &reader;
                    Ok::<_, std::io::Error>(axum::body::Bytes::from_static(&[1; 65536]))
                });
                (
                    StatusCode::PARTIAL_CONTENT,
                    revocable_body(
                        Body::from_stream(chunks),
                        None,
                        stop,
                        GrantDeadline::after(Duration::from_secs(120)).unwrap(),
                    ),
                )
            }
        });
        let shutdown = CancellationToken::new();
        let server = tokio::spawn(
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown.clone().cancelled_owned())
                .into_future(),
        );
        let mut client = tokio::net::TcpStream::connect(addr).await?;
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await?;
        tokio::time::timeout(Duration::from_secs(2), client.read_u8()).await??;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!released.is_cancelled());
        stop.cancel();
        let result = tokio::time::timeout(Duration::from_secs(2), released.cancelled()).await;
        drop(client);
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(2), server).await???;
        result?;
        Ok(())
    }

    #[tokio::test]
    async fn expiry_releases_every_stalled_body_and_denies_buffered_data() -> anyhow::Result<()> {
        let expires = GrantDeadline::after(Duration::from_millis(20))?;
        let stalled = || {
            let released = CancellationToken::new();
            let guard = released.clone().drop_guard();
            let stream = futures_util::stream::repeat_with(move || {
                let _reader = &guard;
                Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"data"))
            });
            let body = revocable_body(
                Body::from_stream(stream),
                None,
                CancellationToken::new(),
                expires.clone(),
            );
            (released, body)
        };
        let (first, body) = stalled();
        let (second, other) = stalled();
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(first.cancelled(), second.cancelled());
        })
        .await?;
        assert!(expires.expired());
        for body in [body, other, stalled().1] {
            assert!(axum::body::to_bytes(body, 4).await?.is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn outstanding_mutations_share_capacity_across_router_replacements() -> anyhow::Result<()>
    {
        let gate = Gate::new(&nonce()?)?;
        let api = || {
            Router::new().route(
                "/api/v1/access-tokens",
                torrplay_server::MutationBudget::protect(
                    axum::routing::get(|| async { StatusCode::OK })
                        .post(|| async { StatusCode::OK }),
                ),
            )
        };
        let private = gate.protect(api());
        let blocked = gate.mobile(api());
        let slots = gate.lan.slots.get().unwrap().clone();
        let reservation = slots.try_acquire_many(16)?;
        let replacement = gate.mobile(api());
        for router in [&blocked, &replacement] {
            assert_eq!(
                send(router, request(Method::POST, "/api/v1/access-tokens"))
                    .await
                    .status(),
                503
            );
            assert_eq!(
                send(router, request(Method::GET, "/api/v1/access-tokens"))
                    .await
                    .status(),
                200
            );
        }
        assert_eq!(
            send(
                &private,
                request(Method::POST, "/api/v1/access-tokens").header(SECRET, gate.secret.clone())
            )
            .await
            .status(),
            200
        );
        drop(reservation);
        assert_eq!(
            send(&replacement, request(Method::POST, "/api/v1/access-tokens"))
                .await
                .status(),
            200
        );
        gate.lan.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn admitted_password_change_clears_tickets_after_caller_disconnects() -> anyhow::Result<()>
    {
        let gate = Gate::new(&nonce()?)?;
        let ticket = gate.prepare_media().unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let resume = Arc::new(tokio::sync::Notify::new());
        let api = gate.mobile(Router::new().route(
            "/api/v1/password",
            torrplay_server::MutationBudget::protect(axum::routing::delete({
                let entered = entered.clone();
                let resume = resume.clone();
                move |req: Request| {
                    let entered = entered.clone();
                    let resume = resume.clone();
                    async move {
                        entered.notify_one();
                        resume.notified().await;
                        (req.extensions()
                            .get::<torrplay::MediaRevocation>()
                            .unwrap()
                            .password)();
                        StatusCode::NO_CONTENT
                    }
                }
            })),
        ));
        let call =
            tokio::spawn(
                async move { send(&api, request(Method::DELETE, "/api/v1/password")).await },
            );
        entered.notified().await;
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        resume.notify_one();
        tokio::time::timeout(Duration::from_secs(2), gate.lan.shutdown()).await?;
        assert!(!gate.pending_media.lock().unwrap().contains(&ticket));
        Ok(())
    }

    #[tokio::test]
    async fn restore_revokes_only_tickets_issued_before_commit() -> anyhow::Result<()> {
        let gate = Gate::new(&nonce()?)?;
        let old = gate.prepare_media().unwrap();
        let grants = gate.clone();
        let api = gate.protect(Router::new().route(
            "/api/v1/backup",
            axum::routing::put(move || async move {
                torrplay::MobileServices::revoke_media_grants(&grants);
                // A new watch can start after publication but before the bridge
                // receives the restore response.
                let fresh = grants.prepare_media().unwrap();
                (StatusCode::OK, fresh)
            }),
        ));
        let reply = send(
            &api,
            request(Method::PUT, "/api/v1/backup").header(SECRET, gate.secret.clone()),
        )
        .await;
        assert_eq!(reply.status(), 200);
        let ticket = axum::body::to_bytes(reply.into_body(), 256).await?;
        let fresh = std::str::from_utf8(&ticket)?;
        let pending = gate.pending_media.lock().unwrap();
        assert!(!pending.contains(&old));
        assert!(pending.contains(fresh));
        Ok(())
    }

    #[tokio::test]
    async fn revocation_keeps_unrelated_media_grants() -> anyhow::Result<()> {
        let secret = nonce()?;
        let gate = Gate::new(&secret)?;
        let app = gate.protect(Router::new().fallback(|req: Request| async move {
            if req.uri().path().ends_with("/missing") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::OK
            }
        }));
        assert!(gate.built_in_session("watch".into(), FILE.into()));
        let issue = send(
            &app,
            request(Method::HEAD, FILE)
                .header(SECRET, &secret)
                .header(ISSUE, "video")
                .header("x-torrplay-session", "watch")
                .header(AUTHORIZATION, "Bearer A"),
        )
        .await;
        let path = format!("{MEDIA}{}", issue.headers()[ISSUE].to_str()?);
        let read = || request(Method::GET, &path).header(ORIGIN, ORIGIN_VALUE);
        assert_eq!(
            send(
                &app,
                request(Method::DELETE, "/api/v1/access-tokens/B")
                    .header(SECRET, &secret)
                    .header(AUTHORIZATION, "Bearer A")
            )
            .await
            .status(),
            200
        );
        assert_eq!(send(&app, read()).await.status(), 200);
        let failed = request(Method::DELETE, "/api/v1/access-tokens/missing")
            .header(SECRET, &secret)
            .header(AUTHORIZATION, "Bearer A");
        assert_eq!(send(&app, failed).await.status(), 404);
        assert_eq!(send(&app, read()).await.status(), 200);
        gate.retain_authorized(|a| a.is_none_or(|h| h != "Bearer A"));
        assert_eq!(send(&app, read()).await.status(), 403);
        Ok(())
    }

    #[test]
    fn only_hidden_listener_failure_fences_local_reads() -> anyhow::Result<()> {
        let gate = Gate::new(&nonce()?)?;
        assert!(gate.demand.admit(None, || true));
        gate.listener_failed();
        assert!(gate.demand.applied.borrow().is_none());
        gate.hidden_listener.store(true, Ordering::Release);
        gate.listener_failed();
        assert_eq!(*gate.demand.applied.borrow(), Some(HashSet::new()));
        assert!(!gate.listener_policy(true));
        Ok(())
    }

    #[test]
    fn polling_compares_the_applied_set_even_when_counts_match() {
        let mut state = Transfers::default();
        let first = state.reconcile("one", vec![("a".into(), false)], |_| true);
        assert!(state.downloads_changed("one", &first));
        state.applied_downloads = Some(("one".into(), first.clone()));
        for _ in 0..4 {
            let next = state.reconcile("one", vec![("a".into(), false)], |_| true);
            assert!(!state.downloads_changed("one", &next));
        }
        assert!(state.downloads_changed("two", &first));
        let moving = state.reconcile("one", vec![("a".into(), true)], |_| true);
        assert_eq!(state.members.len(), 1);
        assert!(state.downloads_changed("one", &moving));
        let other = state.reconcile("one", vec![("b".into(), false)], |_| true);
        assert_eq!(state.members.len(), 1);
        assert!(state.downloads_changed("one", &other));
        for _ in 0..2 {
            let completed = state.reconcile("one", vec![("a".into(), false)], |_| false);
            assert!(state.downloads_changed("one", &completed));
        }
    }

    #[test]
    fn transitions_retain_only_existing_session_members() {
        let mut state = Transfers::default();
        let records = || vec![("disk".to_owned(), true), ("new".to_owned(), true)];
        let allowed = state.reconcile(
            "first",
            vec![("disk".into(), false), ("done".into(), false)],
            |id| id != "done",
        );
        assert_eq!(allowed, HashSet::from(["disk".to_owned()]));
        assert!(state.reconcile("first", records(), |_| true).is_empty());
        assert_eq!(state.members, allowed);
        assert_eq!(
            state.reconcile("first", vec![("disk".into(), false)], |_| true),
            allowed
        );
        assert!(state.reconcile("first", records(), |_| false).is_empty());
        assert!(
            state.members.is_empty(),
            "completion or failure wins during staging"
        );
        assert!(state.reconcile("next", records(), |_| true).is_empty());
        assert!(state.members.is_empty());
    }

    #[tokio::test]
    async fn foreground_reads_wait_for_admission_and_release_independently() {
        let gate = Gate::new(&nonce().unwrap()).unwrap();
        gate.fence_network();
        assert!(!gate.demand.admit(None, || false));
        let stop = CancellationToken::new();
        let mut read = std::pin::pin!(gate.read_lease(FILE, &stop));
        tokio::select! { biased; _ = &mut read => panic!("premature admission"), _ = gate.changed.notified()=>{} }
        let ids = HashSet::from(["t_1".to_owned()]);
        assert_eq!(gate.demand.ids(), ids);
        assert!(!gate.demand.admit(Some(&HashSet::new()), || panic!(
            "downloads raced a pending read"
        )));
        assert!(gate.demand.admit(Some(&ids), || true));
        let first = read.await.unwrap();
        let second = gate.read_lease(FILE, &stop).await.unwrap();
        drop(first);
        assert_eq!(gate.demand.ids(), ids);
        drop(second);
        assert!(
            !gate
                .demand
                .admit(Some(&ids), || panic!("opened for canceled demand"))
        );
        assert!(gate.demand.ids().is_empty());
        stop.cancel();
        assert!(gate.read_lease(FILE, &stop).await.is_err());
        assert!(gate.demand.ids().is_empty());
    }

    const FILE: &str = "/api/v1/torrents/t_1/files/f_2/content";
    fn request(method: Method, path: &str) -> Builder {
        Request::builder().method(method).uri(path)
    }
    async fn send(app: &Router, request: Builder) -> Response {
        app.clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn media_grant_is_bound_to_origin_file_and_session() -> anyhow::Result<()> {
        let secret = nonce()?;
        let gate = Gate::new(&secret)?;
        let app = gate.protect(Router::new().fallback(|req: Request| async move {
            assert_eq!(req.uri().path(), FILE);
            assert_eq!(req.headers()[AUTHORIZATION], "Bearer test");
            assert!(!req.headers().contains_key(SECRET));
            if req.method() == Method::HEAD {
                return StatusCode::OK.into_response();
            }
            assert_eq!(req.headers()[RANGE], "bytes=1-3");
            (
                StatusCode::PARTIAL_CONTENT,
                [(CONTENT_RANGE, "bytes 1-3/5")],
                "123",
            )
                .into_response()
        }));
        let denied = send(&app, request(Method::GET, FILE)).await;
        assert_eq!(denied.status(), 403);
        assert!(gate.built_in_session("video1".into(), FILE.into()));
        let issue = send(
            &app,
            request(Method::HEAD, FILE)
                .header(SECRET, &secret)
                .header(ISSUE, "video")
                .header("x-torrplay-session", "video1")
                .header(AUTHORIZATION, "Bearer test"),
        )
        .await;
        assert_eq!(issue.status(), 204);
        let path = format!("{MEDIA}{}", issue.headers()[ISSUE].to_str()?);
        for origin in ["null", "https://other.invalid"] {
            assert_eq!(
                send(&app, request(Method::GET, &path).header(ORIGIN, origin))
                    .await
                    .status(),
                403
            );
        }
        let read = || {
            request(Method::GET, &path)
                .header(ORIGIN, ORIGIN_VALUE)
                .header(RANGE, "bytes=1-3")
        };
        assert_eq!(
            send(
                &app,
                request(Method::GET, &format!("{path}?other=1")).header(ORIGIN, ORIGIN_VALUE)
            )
            .await
            .status(),
            403
        );
        assert_eq!(
            send(
                &app,
                request(Method::OPTIONS, &path)
                    .header(ORIGIN, ORIGIN_VALUE)
                    .header(ACCESS_CONTROL_REQUEST_METHOD, "GET")
            )
            .await
            .status(),
            204
        );
        assert_eq!(
            send(
                &app,
                request(Method::OPTIONS, &path)
                    .header(ORIGIN, ORIGIN_VALUE)
                    .header(ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .header(ACCESS_CONTROL_REQUEST_HEADERS, "range,authorization")
            )
            .await
            .status(),
            403
        );
        let response = send(&app, read()).await;
        assert_eq!(response.status(), 206);
        assert_eq!(
            response.headers()[ACCESS_CONTROL_ALLOW_ORIGIN],
            ORIGIN_VALUE
        );
        assert_eq!(response.headers()[CONTENT_RANGE], "bytes 1-3/5");
        assert_eq!(
            send(&app, request(Method::DELETE, &path)).await.status(),
            403
        );
        assert_eq!(
            send(&app, request(Method::DELETE, &path).header(SECRET, &secret))
                .await
                .status(),
            204
        );
        assert_eq!(send(&app, read()).await.status(), 403);
        assert!(
            axum::body::to_bytes(response.into_body(), 10)
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn subtitle_cancellation_wins_before_during_and_after_grant_issue() -> anyhow::Result<()>
    {
        let secret = nonce()?;
        let gate = Gate::new(&secret)?;
        let entered = CancellationToken::new();
        let started = entered.clone();
        let app = gate.protect(Router::new().fallback(move |req: Request| {
            let entered = started.clone();
            async move {
                if req.uri().path().contains("/slow/") {
                    entered.cancel();
                    std::future::pending::<()>().await;
                }
                ([(CONTENT_LENGTH, "1")], "x")
            }
        }));
        assert!(gate.built_in_session("watch".into(), FILE.into()));
        let issue = |file: &str, selection: &str| {
            request(
                Method::HEAD,
                &format!("/api/v1/torrents/t_1/files/{file}/content"),
            )
            .header(SECRET, &secret)
            .header(ISSUE, "subtitle")
            .header("x-torrplay-session", "watch")
            .header("x-torrplay-selection", selection)
        };
        assert!(gate.subtitle_session("watch", "old".into(), true));
        let mut slow = std::pin::pin!(send(&app, issue("slow", "old")));
        tokio::select! {
            _ = entered.cancelled() => (),
            _ = &mut slow => panic!("HEAD should still be pending"),
        }
        assert!(gate.subtitle_session("watch", "new".into(), true));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), slow)
                .await?
                .status(),
            403
        );
        assert!(!gate.subtitle_session("watch", "old".into(), false));
        assert_eq!(send(&app, issue("track", "old")).await.status(), 403);
        assert_eq!(send(&app, issue("track", "new")).await.status(), 204);
        for i in 0..=LIMIT {
            let id = i.to_string();
            assert!(gate.subtitle_session("watch", id.clone(), true));
            let issued = send(&app, issue("track", &id)).await;
            assert_eq!(issued.status(), 204);
            let url = format!("{MEDIA}{}", issued.headers()[ISSUE].to_str()?);
            assert!(gate.subtitle_session("watch", id, false));
            assert_eq!(
                send(
                    &app,
                    request(Method::GET, &url).header(ORIGIN, ORIGIN_VALUE)
                )
                .await
                .status(),
                403
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn built_in_watch_rejects_unrelated_subtitles_and_late_grants() -> anyhow::Result<()> {
        let secret = nonce()?;
        let gate = Gate::new(&secret)?;
        let old = gate.clone();
        let app = gate.protect(Router::new().fallback(move || {
            let gate = old.clone();
            async move {
                assert!(gate.built_in_session("new".into(), FILE.into()));
                StatusCode::OK
            }
        }));
        assert!(gate.built_in_session("old".into(), FILE.into()));
        let issue = |kind: &str, path: &str| {
            request(Method::HEAD, path)
                .header(SECRET, &secret)
                .header(ISSUE, kind)
                .header("x-torrplay-session", "old")
        };
        assert_eq!(
            send(
                &app,
                issue("subtitle", "/api/v1/torrents/other/files/sub/content")
            )
            .await
            .status(),
            403
        );
        assert_eq!(send(&app, issue("video", FILE)).await.status(), 403);
        assert!(!gate.built_in_session("old".into(), String::new()));
        Ok(())
    }

    #[tokio::test]
    async fn external_grants_share_foreground_lifetime_without_viewings() -> anyhow::Result<()> {
        let secret = nonce()?;
        let gate = Gate::new(&secret)?;
        let target = FILE.to_owned();
        let expected = target.clone();
        let app = gate.protect(Router::new().fallback(move |req: Request| {
            let expected = expected.clone();
            async move {
                if req.uri().path() == "/api/v1/password" {
                    (req.extensions()
                        .get::<torrplay::MediaRevocation>()
                        .unwrap()
                        .password)();
                }
                if req.method() == Method::DELETE {
                    return StatusCode::NO_CONTENT.into_response();
                }
                assert_eq!(req.uri().to_string(), expected);
                StatusCode::OK.into_response()
            }
        }));
        assert!(gate.foreground_session("current".into(), true));
        assert!(!gate.foreground_session("old".into(), false));
        let issue = |path: &str| {
            request(Method::HEAD, path)
                .header(SECRET, &secret)
                .header("x-torrplay-ticket", gate.prepare_media().unwrap())
                .header(ISSUE, "external")
                .header("x-torrplay-session", "current")
        };
        for invalid in [
            &format!("{FILE}?viewing_id=vwg_test"),
            &format!("{FILE}?viewing_id=vwg_test&token=invalid"),
        ] {
            assert_eq!(send(&app, issue(invalid)).await.status(), 403);
        }
        let delayed = issue(&target);
        let ticket = delayed.headers_ref().unwrap()["x-torrplay-ticket"]
            .to_str()?
            .to_owned();
        gate.revoke_media(&ticket);
        assert_eq!(send(&app, delayed).await.status(), 403);
        let lost = issue(&target);
        let ticket = lost.headers_ref().unwrap()["x-torrplay-ticket"]
            .to_str()?
            .to_owned();
        assert_eq!(send(&app, lost).await.status(), 204);
        gate.revoke_media(&ticket);
        assert_eq!(
            send(&app, request(Method::GET, &format!("{MEDIA}{ticket}")))
                .await
                .status(),
            403
        );
        let result = send(&app, issue(&target)).await;
        let path = format!("{MEDIA}{}", result.headers()[ISSUE].to_str()?);
        assert_eq!(
            send(
                &app,
                request(Method::GET, &path).header(ORIGIN, ORIGIN_VALUE)
            )
            .await
            .status(),
            403
        );
        send(
            &app,
            request(Method::DELETE, "/api/v1/torrents/t_1/files/f_2/preloads/p")
                .header(SECRET, &secret),
        )
        .await;
        assert_eq!(send(&app, request(Method::GET, &path)).await.status(), 200);
        send(
            &app,
            request(Method::DELETE, "/api/v1/password").header(SECRET, &secret),
        )
        .await;
        assert_eq!(send(&app, request(Method::GET, &path)).await.status(), 403);
        let second = send(&app, issue(&target)).await;
        let path = format!("{MEDIA}{}", second.headers()[ISSUE].to_str()?);
        let third = send(&app, issue(&target)).await;
        let other = format!("{MEDIA}{}", third.headers()[ISSUE].to_str()?);
        assert_eq!(send(&app, request(Method::GET, &path)).await.status(), 200);
        assert_eq!(send(&app, request(Method::GET, &other)).await.status(), 200);
        for _ in 2..LIMIT - 2 {
            assert_eq!(send(&app, issue(&target)).await.status(), 204);
        }
        assert_eq!(send(&app, issue(&target)).await.status(), 429);
        assert_eq!(send(&app, request(Method::GET, &path)).await.status(), 200);
        let key = other.strip_prefix(MEDIA).unwrap();
        gate.grants.lock().unwrap().get_mut(key).unwrap().expires =
            GrantDeadline::after(Duration::ZERO)?;
        assert_eq!(send(&app, request(Method::GET, &other)).await.status(), 403);
        assert_eq!(send(&app, issue(&target)).await.status(), 204);
        assert_eq!(send(&app, issue(&target)).await.status(), 429);
        gate.revoke_credential("Bearer other");
        assert!(gate.foreground_session("current".into(), false));
        assert_eq!(send(&app, request(Method::GET, &path)).await.status(), 403);
        assert_eq!(send(&app, issue(&target)).await.status(), 403);
        Ok(())
    }
}
