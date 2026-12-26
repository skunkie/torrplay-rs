// SPDX-FileCopyrightText: 2026 TorrPlay
// SPDX-License-Identifier: MIT

//! Discovery belongs to the active network. Persist only the user's preference.

use crate::{
    App, MobileServices,
    problem::{Problem, ProblemType},
};
use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;
use torrplay_core::engine::{Engine, TransferOwner};
use torrplay_dlna::ssdp::{Announcer, Config, Prepared};

#[derive(Clone)]
pub(crate) struct Admission {
    pub address: SocketAddr,
    pub device: String,
    pub stop: CancellationToken,
    pub owner: TransferOwner,
    pub subscriptions: Arc<torrplay_dlna::gena::Subscriptions>,
    active: watch::Sender<()>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Discovery {
    Disabled,
    Inactive,
    NoAddress,
    Starting,
    Running,
    Failed,
    MulticastUnavailable,
}

pub(crate) struct Supervisor {
    status: watch::Sender<Discovery>,
    pending: watch::Sender<Arc<Pending>>,
    permission_check: Arc<Mutex<()>>,
    pub(crate) session: Mutex<Session>,
    // Only the durable preference change, excluding network teardown.
    pub(crate) preference_commit: Mutex<()>,
    // A TV may fetch LOCATION during the very first SSDP send. Only
    // description reads wait for publication, never control or media.
    activation: Mutex<()>,
    admission: watch::Sender<Option<Admission>>,
}

impl Default for Supervisor {
    fn default() -> Self {
        Self {
            status: watch::Sender::new(Discovery::Disabled),
            pending: watch::Sender::new(Default::default()),
            permission_check: Default::default(),
            session: Mutex::default(),
            preference_commit: Mutex::default(),
            activation: Mutex::default(),
            admission: watch::Sender::new(None),
        }
    }
}

#[derive(Default)]
pub(crate) struct Session {
    #[cfg(test)]
    before_publication: Option<tokio::sync::oneshot::Receiver<()>>,
    binding: Option<(SocketAddr, String, CancellationToken)>,
    worker: Option<(Announcer, Multicast)>,
    multicast: Arc<Mutex<()>>,
    // Disabling sharing also invalidates queued followers on the same listener.
    generation: CancellationToken,
    goodbye: Option<torrplay_dlna::ssdp::GoodbyePermission>,
}

// Snapshot the next outcome before queuing, even if the leader is still
// waiting for the write lane. A later retry sees a fresh slot. Only the
// discovery result is shared, never request validation or other edits.
#[derive(Default)]
pub(crate) struct Pending(OnceLock<(CancellationToken, Outcome)>);

#[derive(Clone, Copy)]
enum Outcome {
    Accepted,
    Unavailable,
}

impl Supervisor {
    pub(crate) fn pending(&self) -> Arc<Pending> {
        self.pending.borrow().clone()
    }

    // The session lock serializes publication with all consumers.
    fn complete(&self, generation: &CancellationToken, outcome: Outcome) {
        let pending = self.pending.send_replace(Default::default());
        let _ = pending.0.set((generation.clone(), outcome));
    }
}

// Android owns one Wi-Fi lock. Even a cancelled preparation must finish
// releasing it before a subsequent acquisition can enter the platform.
struct Multicast(Option<(Arc<dyn MobileServices>, tokio::sync::OwnedMutexGuard<()>)>);
impl Multicast {
    async fn prepare(
        mobile: Arc<dyn MobileServices>,
        permit: tokio::sync::OwnedMutexGuard<()>,
        open: impl FnOnce() -> std::io::Result<Prepared> + Send + 'static,
    ) -> Result<Option<(Prepared, Self)>, Problem> {
        tokio::task::spawn_blocking(move || {
            if !mobile.permitted() {
                return Err(ineligible());
            }
            if !mobile.multicast(true) {
                return Ok(None);
            }
            if let Ok(socket) = open() {
                Ok(Some((socket, Self(Some((mobile, permit))))))
            } else {
                if !mobile.multicast(false) {
                    tracing::warn!("could not release multicast lock after socket failure");
                }
                Ok(None)
            }
        })
        .await
        .map_err(|_| unavailable())?
    }

    fn release(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let (mobile, permit) = self.0.take()?;
        Some(tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if !mobile.multicast(false) {
                tracing::warn!("could not release multicast lock");
            }
        }))
    }

    async fn finish(mut self) {
        if let Some(handle) = self.release()
            && let Err(error) = handle.await
        {
            tracing::error!(%error, "multicast cleanup failed");
        }
    }
}
impl Drop for Multicast {
    fn drop(&mut self) {
        // Cancellation fallback. The permit stays with the blocking job.
        drop(self.release());
    }
}

pub(crate) struct Attempt {
    socket: Prepared,
    lock: Multicast,
}

impl Attempt {
    pub(crate) async fn discard(self) {
        drop(self.socket);
        self.lock.finish().await;
    }
}

impl Session {
    pub(crate) fn verify(&self) -> Result<&(SocketAddr, String, CancellationToken), Problem> {
        // Admitted writes outlive HTTP connections. A replacement can have
        // the same address but must never authorize the old listener's PATCH.
        if TransferOwner::current().is_some_and(|owner| owner.retired()) {
            return Err(ineligible());
        }
        self.binding
            .as_ref()
            .filter(|(_, _, stop)| !stop.is_cancelled())
            .ok_or_else(ineligible)
    }

    pub(crate) async fn commit_enable(
        &self,
        store: &torrplay_store::Store,
        settings: torrplay_store::StoredSettings,
    ) -> Result<(), Problem> {
        // Stop can retire the listener while the write waits for SQLite.
        // Capture the request owner before leaving this task.
        let stop = self.verify()?.2.clone();
        let owner = TransferOwner::current();
        store
            .set_settings_if(settings, move || {
                !stop.is_cancelled() && owner.is_none_or(|owner| !owner.retired())
            })
            .await
            .map_err(|error| match error {
                torrplay_store::StoreError::SettingsCanceled => ineligible(),
                other => crate::app::store_failed(other),
            })
    }

    pub(crate) fn renamed(&self) {
        if let Some((worker, _)) = &self.worker {
            worker.renamed()
        }
    }

    pub(crate) fn finished(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|(worker, _)| worker.finished())
    }

    pub(crate) async fn prepare<E: Engine>(
        &self,
        app: &App<E>,
        overlap: Option<Arc<Pending>>,
    ) -> Result<Option<Attempt>, Problem> {
        let Some(mobile) = app.mobile_services().cloned() else {
            return Ok(None);
        };
        let (address, device, _) = self.verify()?;
        let IpAddr::V4(ip) = address.ip() else {
            return Err(ineligible());
        };
        if !ip.is_private() {
            return Err(ineligible());
        }
        let server = app.media_server().ok_or_else(ineligible)?;
        let shared = overlap
            .as_ref()
            .and_then(|prior| prior.0.get())
            .filter(|(generation, _)| !generation.is_cancelled())
            .map(|(_, outcome)| *outcome);
        if self.worker.is_some() || shared.is_some() {
            if !tokio::task::spawn_blocking(move || mobile.permitted())
                .await
                .unwrap_or(false)
            {
                return Err(ineligible());
            }
            self.verify()?;
            return match shared {
                Some(Outcome::Unavailable) => Err(unavailable()),
                _ => Ok(None),
            };
        }
        let permit = self.multicast.clone().lock_owned().await;
        let device = device.clone();
        let config = Config::new(
            server.device.uuid.clone(),
            format!("http://{address}/dlna/description.xml"),
            ip,
        );
        let prepared = Multicast::prepare(mobile, permit, move || {
            Announcer::prepare(config, Some(&device))
        })
        .await?;
        let Some((socket, lock)) = prepared else {
            app.discovery
                .complete(&self.generation, Outcome::Unavailable);
            // An explicit request can win the session before the automatic
            // startup watcher. Consume that startup on failure as well.
            if app.settings().explicit.effective().dlna_enabled {
                app.discovery
                    .status
                    .send_replace(Discovery::MulticastUnavailable);
            }
            return Err(unavailable());
        };
        let attempt = Attempt { socket, lock };
        if let Err(error) = self.verify() {
            attempt.discard().await;
            return Err(error);
        }
        Ok(Some(attempt))
    }

    pub(crate) async fn close<E: Engine>(&mut self, app: &App<E>, status: Discovery) {
        if status != Discovery::Failed {
            self.generation.cancel();
            self.generation = CancellationToken::new();
        }
        let admission = app.discovery.admission.send_replace(None);
        if let Some(admit) = &admission {
            admit.owner.retire();
            admit.stop.cancel();
        }
        app.discovery.status.send_replace(status);
        if let Some((worker, lock)) = self.worker.take() {
            // An orderly withdrawal can still authorize each goodbye
            // datagram. Join delayed replies even when permission is lost.
            if let Err(error) = worker.stop().await {
                tracing::warn!(%error, "DLNA discovery stopped unexpectedly");
            }
            lock.finish().await;
        }
        if let Some(admit) = admission {
            // No later reader or callback can subscribe to this attempt.
            // Wait for bodies and deliveries before admitting a new worker.
            admit.active.closed().await;
            app.release_lan(&admit.owner).await;
        }
    }

    pub(crate) async fn activate<E: Engine>(&mut self, app: &App<E>, attempt: Attempt) {
        let Some((address, device, stop)) = &self.binding else {
            attempt.discard().await;
            return;
        };
        let Attempt { socket, lock } = attempt;
        let publication = app.discovery.activation.lock().await;
        app.discovery.status.send_replace(Discovery::Starting);
        let mut preference = app.media_server_setting();
        let result = tokio::select! {
            biased;
            () = stop.cancelled() => None,
            _ = preference.wait_for(|setting| !setting.enabled) => None,
            result = socket.activate_with_goodbye(stop.clone(), self.goodbye.clone()) => Some(result),
        };
        let Some(result) = result else {
            drop(publication);
            lock.finish().await;
            return;
        };
        #[cfg(test)]
        if let Some(resume) = self.before_publication.take() {
            tokio::select! {
                _ = resume => {},
                _ = preference.wait_for(|setting| !setting.enabled) => {},
            }
        }
        // A disable can commit between the last send and publication.
        // Serialize publication with the disable's final eligibility check.
        // No socket or teardown work runs under the write lane.
        let commit = app.write_lane().await;
        if stop.is_cancelled() || !preference.borrow().enabled {
            drop(commit);
            drop(publication);
            if let Ok(worker) = result {
                let _ = worker.stop().await;
            }
            lock.finish().await;
            return;
        }
        // A new retry after failure is independent, even during cleanup.
        app.discovery.complete(&self.generation, Outcome::Accepted);
        match result {
            Ok(worker) => {
                let lifetime = worker.lifetime();
                self.worker = Some((worker, lock));
                app.discovery.admission.send_replace(Some(Admission {
                    address: *address,
                    device: device.clone(),
                    stop: lifetime,
                    owner: Default::default(),
                    subscriptions: Default::default(),
                    active: watch::channel(()).0,
                }));
                app.discovery.status.send_replace(Discovery::Running);
            }
            Err(_) => {
                app.discovery.status.send_replace(Discovery::Failed);
                drop(commit);
                drop(publication);
                lock.finish().await;
            }
        }
    }
}

fn ineligible() -> Problem {
    Problem::new(
        ProblemType::LifecycleConflict,
        "DLNA requires active LAN access on a private IPv4 address.",
    )
}
fn unavailable() -> Problem {
    Problem::engine_unavailable(
        "Could not prepare multicast discovery on this network.",
        None,
    )
}

impl<E: Engine> App<E> {
    pub async fn release_lan(&self, owner: &TransferOwner) {
        owner.retire();
        self.engine().release_transfers(owner);
        self.inference().release_indexes(owner).await;
    }

    /// Called after retiring the old listener. Its last enable may have
    /// passed the store's cancellation check without publishing settings
    /// yet. Never wait for disk or discovery shutdown on Android's UI thread.
    pub fn confirms_dlna(&self, expected: bool) -> bool {
        let Ok(_commit) = self.discovery.preference_commit.try_lock() else {
            return false;
        };
        self.settings().explicit.effective().dlna_enabled == expected
    }

    pub fn discovery_sender(&self) -> watch::Sender<Discovery> {
        self.discovery.status.clone()
    }
    pub(crate) fn dlna_binding(&self) -> Option<Admission> {
        self.discovery
            .admission
            .borrow()
            .clone()
            .filter(|binding| !binding.stop.is_cancelled())
    }
    pub(crate) async fn admit_description(&self) -> Option<(Admission, watch::Receiver<()>)> {
        // Only the bounded initial SSDP sends hold publication. A second
        // deadline here could expire just before the last successful send.
        let _publication = self.discovery.activation.lock().await;
        self.admit_dlna()
    }
    pub(crate) fn admit_dlna(&self) -> Option<(Admission, watch::Receiver<()>)> {
        // Register while holding the watch borrow, before close can take
        // the admission and observe an empty set of borrowers.
        let current = self.discovery.admission.borrow();
        let admit = current.as_ref().filter(|a| !a.stop.is_cancelled())?;
        Some((admit.clone(), admit.active.subscribe()))
    }
    pub(crate) async fn discovery_status(&self) -> torrplay_api::SystemDlna {
        use torrplay_api::{DlnaDiscoveryReason as Reason, SystemDlnaStatus as Status};
        let permitted = if self.settings().explicit.effective().dlna_enabled
            && let Some(mobile) = self.mobile_services().cloned()
        {
            let guard = self.discovery.permission_check.clone().lock_owned().await;
            tokio::task::spawn_blocking(move || {
                let _guard = guard;
                mobile.permitted()
            })
            .await
            .unwrap_or(false)
        } else {
            true
        };
        let enabled = self.settings().explicit.effective().dlna_enabled;
        if enabled && !permitted {
            return torrplay_api::SystemDlna {
                status: Status::Unavailable,
                reason: Some(Reason::PermissionRequired),
            };
        }
        let state = if enabled {
            *self.discovery.status.borrow()
        } else {
            Discovery::Disabled
        };
        let (status, reason) = match state {
            Discovery::Disabled if enabled && self.platform.is_android() => {
                (Status::Unavailable, Some(Reason::LanInactive))
            }
            Discovery::Disabled if enabled => (Status::Starting, None),
            Discovery::Disabled => (Status::Disabled, None),
            Discovery::Inactive => (Status::Unavailable, Some(Reason::LanInactive)),
            Discovery::NoAddress => (Status::Unavailable, Some(Reason::NoEligibleIpv4)),
            Discovery::Starting => (Status::Starting, None),
            Discovery::Running => (Status::Running, None),
            Discovery::Failed => (Status::Failed, Some(Reason::DiscoveryFailed)),
            Discovery::MulticastUnavailable => (Status::Failed, Some(Reason::MulticastUnavailable)),
        };
        torrplay_api::SystemDlna { status, reason }
    }

    /// Install the binding before the first HTTP request can observe it.
    /// The listener owns the returned worker until withdrawal completes.
    pub async fn bind_lan(
        self: Arc<Self>,
        address: SocketAddr,
        device: String,
        stop: CancellationToken,
        goodbye: Option<torrplay_dlna::ssdp::GoodbyePermission>,
    ) -> Option<impl Future<Output = ()> + Send + 'static> {
        let mut settings = self.media_server_setting();
        {
            let mut session = tokio::select! {
                biased;
                () = stop.cancelled() => return None,
                session = self.discovery.session.lock() => session,
            };
            session.binding = Some((address, device, stop.clone()));
            session.goodbye = goodbye;
            let enabled = settings.borrow_and_update().enabled;
            if !matches!(address.ip(),IpAddr::V4(ip) if ip.is_private()) {
                self.discovery.status.send_replace(Discovery::NoAddress);
            } else if enabled {
                self.discovery.status.send_replace(Discovery::Starting);
            }
        }
        Some(async move { self.watch_lan(settings, stop).await })
    }

    async fn watch_lan(
        &self,
        mut settings: watch::Receiver<crate::MediaServerSetting>,
        stop: CancellationToken,
    ) {
        let mut admission = self.discovery.admission.subscribe();
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let lifetime = admission
                .borrow_and_update()
                .as_ref()
                .map(|active| active.stop.clone());
            let tick = tokio::select! {
                biased;
                () = stop.cancelled() => break,
                Some(()) = futures_util::future::OptionFuture::from(
                    lifetime.as_ref().map(CancellationToken::cancelled)
                ) => false,
                _ = admission.changed() => continue,
                _ = settings.changed() => false,
                _ = interval.tick() => true,
            };
            let mut session = self.discovery.session.lock().await;
            let enabled = settings.borrow_and_update().enabled;
            let starting = *self.discovery.status.borrow() == Discovery::Starting;
            if !enabled && session.worker.is_some() {
                session.close(self, Discovery::Disabled).await;
            } else if enabled
                && starting
                // Never queue for restore while holding the session lock.
                // A later tick rechecks both the preference and readiness.
                && let Ok(_startup) = self.lifecycle()
                && self.require_engine().is_ok()
            {
                // The listener can precede engine readiness. Only a pending
                // startup waits here. Failed attempts need explicit retry.
                match session.prepare(self, None).await {
                    Ok(Some(attempt)) => session.activate(self, attempt).await,
                    Ok(None) => {}
                    Err(_) => {
                        self.discovery
                            .status
                            .send_replace(Discovery::MulticastUnavailable);
                    }
                }
            } else if session.finished() {
                session.close(self, Discovery::Failed).await;
            }
            if tick && let Some((admit, _delivery)) = self.admit_dlna() {
                drop(session);
                tokio::select! {
                    biased;
                    ()=admit.stop.cancelled()=>{},
                    ()=self.notify_media_server_subscribers()=>{}
                }
            }
        }
        let mut session = self.discovery.session.lock().await;
        session.close(self, Discovery::Inactive).await;
        session.binding = None;
        session.goodbye = None;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use torrplay_api::{DlnaDiscoveryReason, SystemDlnaStatus};
    use torrplay_core::fake::FakeEngine;
    use torrplay_store::Store;

    pub(crate) struct Blocked;
    impl MobileServices for Blocked {
        fn multicast(&self, _: bool) -> bool {
            false
        }
        fn backup_headroom_mib(&self) -> Option<usize> {
            None
        }
    }

    async fn settings_patch(
        app: &Arc<App<FakeEngine>>,
        patch: &'static str,
    ) -> axum::http::StatusCode {
        use axum::{
            extract::State,
            http::{HeaderMap, header},
            response::IntoResponse,
        };
        let response = crate::settings::get(State(app.clone()), HeaderMap::new())
            .await
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_MATCH, response.headers()[header::ETAG].clone());
        headers.insert(
            header::CONTENT_TYPE,
            "application/merge-patch+json".parse().unwrap(),
        );
        crate::settings::update(State(app.clone()), headers, patch.into())
            .await
            .into_response()
            .status()
    }

    #[tokio::test]
    async fn shutdown_rejects_queued_discovery_patches_before_and_after_preparation() {
        for (patch, preparing) in [
            (r#"{"dlna_name":"Test","log_level":"debug"}"#, false),
            (r#"{"dlna_enabled":false,"log_level":"debug"}"#, false),
            (r#"{"dlna_enabled":null,"log_level":"debug"}"#, false),
            (r#"{"dlna_enabled":true,"log_level":"debug"}"#, true),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let (store, contents) = Store::open(directory.path()).unwrap();
            let app = Arc::new(
                App::new(Arc::new(FakeEngine::new()), store)
                    .with_platform(crate::Platform::Android(Arc::new(Blocked)))
                    .with_settings(contents.settings)
                    .with_media_server(torrplay_dlna::description::Device {
                        uuid: "test".into(),
                        version: "1".into(),
                    }),
            );
            app.restore(Vec::new()).await.unwrap();
            let before = app.settings();
            let mut session = app.discovery.session.lock().await;
            let stop = CancellationToken::new();
            session.binding = Some((
                "192.168.0.12:8642".parse().unwrap(),
                "test".into(),
                stop.clone(),
            ));
            let permit = session.multicast.clone().lock_owned().await;
            drop(session);
            let lane = if preparing {
                None
            } else {
                Some(app.write_lane().await)
            };
            let mut request = std::pin::pin!(settings_patch(&app, patch));
            assert!(futures_util::poll!(&mut request).is_pending());
            assert!(app.discovery.session.try_lock().is_err());
            app.begin_shutdown();
            // A retiring binding alone would yield a conflict on revalidation.
            stop.cancel();
            drop(lane);
            drop(permit);
            assert_eq!(
                request.await,
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "{patch}"
            );
            assert_eq!(app.settings(), before);
            app.close_store().await.unwrap();
            let (store, reopened) = Store::open(directory.path()).unwrap();
            assert_eq!(reopened.settings, before);
            store.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn cancelled_acquisition_keeps_the_permit_until_platform_release_finishes() {
        struct Delayed {
            entered: tokio::sync::Notify,
            releasing: tokio::sync::Notify,
            resume: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        }
        impl MobileServices for Delayed {
            fn backup_headroom_mib(&self) -> Option<usize> {
                None
            }
            fn multicast(&self, acquire: bool) -> bool {
                if acquire {
                    self.entered.notify_one();
                } else {
                    self.releasing.notify_one();
                }
                self.resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                true
            }
        }
        let (resume, wait) = std::sync::mpsc::channel();
        let mobile = Arc::new(Delayed {
            entered: Default::default(),
            releasing: Default::default(),
            resume: std::sync::Mutex::new(wait),
        });
        let session = Session::default();
        let permit = session.multicast.clone().lock_owned().await;
        let mut config = Config::new(
            "test".into(),
            "location".into(),
            std::net::Ipv4Addr::LOCALHOST,
        );
        config.interface = None;
        config.bind = "127.0.0.1:0".parse().unwrap();
        {
            let acquire = Multicast::prepare(mobile.clone(), permit, move || {
                Announcer::prepare(config, None)
            });
            tokio::select! {
                () = mobile.entered.notified() => {},
                _ = acquire => panic!("acquisition returned before resume"),
            }
        }
        assert!(session.multicast.try_lock().is_err());
        resume.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), mobile.releasing.notified())
            .await
            .unwrap();
        assert!(session.multicast.try_lock().is_err());
        resume.send(()).unwrap();
        let _next = tokio::time::timeout(Duration::from_secs(2), session.multicast.lock())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn overlapping_enables_share_a_failed_preparation_and_allow_unrelated_writes() {
        use axum::http::StatusCode;
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Stalled {
            entered: tokio::sync::Notify,
            resume: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
            calls: AtomicUsize,
        }
        impl MobileServices for Stalled {
            fn backup_headroom_mib(&self) -> Option<usize> {
                None
            }
            fn multicast(&self, acquire: bool) -> bool {
                assert!(acquire);
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    self.entered.notify_one();
                    self.resume
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                }
                false
            }
        }
        let (resume, wait) = std::sync::mpsc::channel();
        let mobile = Arc::new(Stalled {
            entered: Default::default(),
            resume: std::sync::Mutex::new(wait),
            calls: AtomicUsize::new(0),
        });
        let directory = tempfile::tempdir().unwrap();
        let (store, mut contents) = Store::open(directory.path()).unwrap();
        contents.settings.explicit.dlna_enabled = Some(true);
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(mobile.clone()))
                .with_settings(contents.settings)
                .with_media_server(torrplay_dlna::description::Device {
                    uuid: "test".into(),
                    version: "1".into(),
                }),
        );
        app.restore(Vec::new()).await.unwrap();
        let stop = CancellationToken::new();
        let watcher = app
            .clone()
            .bind_lan(
                "192.168.0.12:8642".parse().unwrap(),
                "test".into(),
                stop.clone(),
                None,
            )
            .await
            .unwrap();
        let retry = || settings_patch(&app, r#"{"dlna_enabled":true}"#);
        let mut first = std::pin::pin!(retry());
        tokio::select! {
            () = mobile.entered.notified() => {},
            status = &mut first => panic!("premature response {status}"),
            () = tokio::time::sleep(Duration::from_secs(2)) => panic!("multicast acquisition did not start"),
        }
        let edit = tokio::time::timeout(
            Duration::from_secs(2),
            settings_patch(&app, r#"{"log_level":"debug"}"#),
        )
        .await
        .unwrap();
        assert_eq!(edit, StatusCode::OK);
        let mut second = std::pin::pin!(retry());
        assert!(futures_util::poll!(&mut second).is_pending());
        resume.send(()).unwrap();
        assert_eq!(first.await, StatusCode::PRECONDITION_FAILED);
        assert_eq!(second.await, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(mobile.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            app.discovery_status().await.reason,
            Some(DlnaDiscoveryReason::MulticastUnavailable)
        );
        // The watcher has not run yet. Starting it must not consume another
        // multicast acquisition, even when two more callers are queued.
        let mut watcher = std::pin::pin!(watcher);
        assert!(futures_util::poll!(&mut watcher).is_pending());
        let lane = app.write_lane().await;
        let mut next = std::pin::pin!(retry());
        let mut queued = std::pin::pin!(retry());
        assert!(futures_util::poll!(&mut next).is_pending());
        assert!(futures_util::poll!(&mut queued).is_pending());
        drop(lane);
        assert_eq!(next.await, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(queued.await, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(mobile.calls.load(Ordering::SeqCst), 2);
        stop.cancel();
        watcher.await;
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn retry_during_startup_shares_acceptance_even_if_the_first_send_fails() {
        use axum::http::StatusCode;
        let directory = tempfile::tempdir().unwrap();
        let (store, mut contents) = Store::open(directory.path()).unwrap();
        contents.settings.explicit.dlna_enabled = Some(true);
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(Arc::new(Blocked)))
                .with_settings(contents.settings)
                .with_media_server(torrplay_dlna::description::Device {
                    uuid: "test".into(),
                    version: "1".into(),
                }),
        );
        app.restore(Vec::new()).await.unwrap();
        let mut session = app.discovery.session.lock().await;
        session.binding = Some((
            "192.168.0.12:8642".parse().unwrap(),
            "test".into(),
            CancellationToken::new(),
        ));
        let mut config = Config::new(
            "test".into(),
            "location".into(),
            std::net::Ipv4Addr::LOCALHOST,
        );
        config.interface = None;
        config.bind = "127.0.0.1:0".parse().unwrap();
        // IPv6 destination on an IPv4 socket deterministically fails the first send.
        config.announce_to = "[::1]:1900".parse().unwrap();
        let attempt = Attempt {
            socket: Announcer::prepare(config, None).unwrap(),
            lock: Multicast(None),
        };
        app.discovery.status.send_replace(Discovery::Starting);
        let mut follower = std::pin::pin!(settings_patch(
            &app,
            r#"{"dlna_enabled":true,"dlna_name":"Updated"}"#
        ));
        assert!(futures_util::poll!(&mut follower).is_pending());
        session.activate(&app, attempt).await;
        drop(session);
        assert_eq!(follower.await, StatusCode::OK);
        assert_eq!(app.settings().explicit.dlna_name(), "Updated");
        assert_eq!(
            app.discovery_status().await.status,
            SystemDlnaStatus::Failed
        );
        assert_eq!(
            settings_patch(&app, r#"{"dlna_enabled":true}"#).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn public_html_is_distinct_from_the_bridge_and_ignores_private_headers() {
        use axum::{
            body::{Body, to_bytes},
            extract::ConnectInfo,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(Arc::new(Blocked)))
                .with_client_files(Arc::new(|path| {
                    (path == "index.html").then_some(crate::ClientFile {
                        bytes: std::borrow::Cow::Borrowed(b"<head></head>"),
                        sha256: [0; 32],
                    })
                })),
        );
        let peer = "192.168.0.12:8642".parse::<SocketAddr>().unwrap();
        let public = crate::lan_router(
            app.clone(),
            crate::LanBinding {
                address: peer,
                hosts: Default::default(),
                owner: Default::default(),
            },
        );
        let req = |path: &str| {
            Request::builder()
                .uri(path)
                .header("host", "192.168.0.12")
                .extension(ConnectInfo(peer))
                .body(Body::empty())
                .unwrap()
        };
        let shell = public
            .clone()
            .oneshot(req("/settings/backup"))
            .await
            .unwrap();
        assert_eq!(shell.status(), StatusCode::OK);
        let html = to_bytes(shell.into_body(), 512).await.unwrap();
        assert!(
            std::str::from_utf8(&html)
                .unwrap()
                .contains(r#"name="torrplay-server" content="android""#)
        );
        for path in [
            "/android-media/secret",
            "/android-transfers",
            "/stremio/manifest.json",
            "/dlna/description.xml",
            "/api/v1/missing",
        ] {
            assert_eq!(
                public.clone().oneshot(req(path)).await.unwrap().status(),
                StatusCode::NOT_FOUND,
                "{path}"
            );
        }
        for path in ["/dlna/description.xml", "/dlna/missing"] {
            let mut removed = req(path);
            removed
                .headers_mut()
                .insert("host", "removed.example".parse().unwrap());
            let denied = public.clone().oneshot(removed).await.unwrap();
            assert_eq!(denied.status(), StatusCode::MISDIRECTED_REQUEST);
            assert!(denied.headers().contains_key("x-request-id"));
            let body = to_bytes(denied.into_body(), 4096).await.unwrap();
            let problem: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(
                problem["detail"]
                    .as_str()
                    .unwrap()
                    .contains("Network and DLNA")
            );
            let inactive = public.clone().oneshot(req(path)).await.unwrap();
            assert_eq!(inactive.status(), StatusCode::NOT_FOUND);
            assert!(inactive.headers().contains_key("x-request-id"));
        }
        let mut export = req("/api/v1/backup");
        for tier in ["128", "64"] {
            export
                .headers_mut()
                .append("x-torrplay-inspection-mib", tier.parse().unwrap());
        }
        let denied = public.oneshot(export).await.unwrap();
        assert_eq!(denied.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!denied.headers().contains_key("x-torrplay-capacity"));
        let local = crate::private_router(app.clone());
        assert_eq!(
            local.oneshot(req("/")).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn retirement_while_queued_rolls_back_the_entire_enable() {
        let directory = tempfile::tempdir().unwrap();
        let (store, contents) = Store::open(directory.path()).unwrap();
        let mut edited = contents.settings.clone();
        edited.version += 1;
        edited.explicit.dlna_enabled = Some(true);
        edited.explicit.background_downloads_enabled = Some(false);
        for stop_listener in [false, true] {
            let owner = TransferOwner::default();
            let stop = CancellationToken::new();
            let session = Session {
                binding: Some((
                    "192.168.0.12:8642".parse().unwrap(),
                    "test".into(),
                    stop.clone(),
                )),
                ..Default::default()
            };
            let paused = store.pause_next_write();
            let mut commit =
                std::pin::pin!(owner.scope(session.commit_enable(&store, edited.clone())));
            assert!(futures_util::poll!(&mut commit).is_pending());
            let resume = paused.await.unwrap();
            if stop_listener {
                stop.cancel();
            } else {
                owner.retire();
            }
            resume.send(()).unwrap();
            assert_eq!(
                commit.await.unwrap_err().problem_type(),
                ProblemType::LifecycleConflict
            );
        }
        store.close().await.unwrap();
        let (store, reopened) = Store::open(directory.path()).unwrap();
        assert_eq!(reopened.settings, contents.settings);
        store.close().await.unwrap();
    }

    #[tokio::test]
    async fn detached_enable_and_retry_cannot_use_a_replacement_listener() {
        use axum::{
            body::Body,
            extract::ConnectInfo,
            http::{Request, StatusCode, header},
        };
        use tower::ServiceExt;

        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(Arc::new(Blocked)))
                .with_media_server(torrplay_dlna::description::Device {
                    uuid: "test".into(),
                    version: "1".into(),
                }),
        );
        app.restore(Vec::new()).await.unwrap();

        let address = "192.168.0.12:8642".parse::<SocketAddr>().unwrap();
        let budget = crate::MutationBudget {
            slots: Arc::new(tokio::sync::Semaphore::new(1)),
            tasks: tokio_util::task::TaskTracker::new(),
            changed: Arc::default(),
        };
        let router = |owner| {
            crate::lan_router(
                app.clone(),
                crate::LanBinding {
                    owner,
                    address,
                    hosts: Default::default(),
                },
            )
            .layer(axum::Extension(budget.clone()))
        };
        let request = || {
            Request::builder()
                .uri("/api/v1/settings")
                .header(header::HOST, address.to_string())
                .extension(ConnectInfo(address))
        };
        for enabled in [false, true] {
            let mut settings = app.settings();
            settings.explicit.dlna_enabled = Some(enabled);
            app.set_settings(settings);
            let original = TransferOwner::default();
            let old = router(original.clone());
            let replacement = router(TransferOwner::default());
            let read = || {
                replacement
                    .clone()
                    .oneshot(request().body(Body::empty()).unwrap())
            };
            let tag = read().await.unwrap().headers()[header::ETAG].clone();
            let patch = || {
                request()
                    .method("PATCH")
                    .header(header::IF_MATCH, tag.clone())
                    .header(header::CONTENT_TYPE, "application/merge-patch+json")
                    .body(Body::from(r#"{"dlna_enabled":true}"#))
                    .unwrap()
            };

            let mut session = app.discovery.session.lock().await;
            let mut pending = std::pin::pin!(old.oneshot(patch()));
            std::future::poll_fn(|cx| {
                assert!(pending.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            original.retire();
            session.binding = Some((address, "replacement".into(), CancellationToken::new()));
            drop(session);
            let stale = pending.await.unwrap();
            assert_eq!(
                stale.status(),
                StatusCode::CONFLICT,
                "saved preference {enabled}"
            );
            assert_eq!(app.settings().explicit.dlna_enabled, Some(enabled));
            assert_eq!(read().await.unwrap().headers()[header::ETAG], tag);
            // A request owned by the new listener can reach multicast preparation.
            let fresh = replacement.oneshot(patch()).await.unwrap();
            assert_eq!(fresh.status(), StatusCode::SERVICE_UNAVAILABLE);
        }
        budget.tasks.close();
        budget.tasks.wait().await;
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn renaming_between_ticks_does_not_deliver_a_subscription_early() {
        use torrplay_dlna::gena::{Service, Subscribe};

        let directory = tempfile::tempdir().unwrap();
        let (store, mut contents) = Store::open(directory.path()).unwrap();
        contents.settings.explicit.dlna_enabled = Some(true);
        let app = App::new(Arc::new(FakeEngine::new()), store)
            .with_platform(crate::Platform::Android(Arc::new(Blocked)))
            .with_settings(contents.settings)
            .with_media_server(torrplay_dlna::description::Device {
                uuid: "test".into(),
                version: "1".into(),
            });
        app.restore(Vec::new()).await.unwrap();
        let stop = CancellationToken::new();
        let callback = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = callback.local_addr().unwrap();
        let binding = Admission {
            address,
            device: "lo".into(),
            stop: stop.child_token(),
            owner: Default::default(),
            subscriptions: Default::default(),
            active: watch::channel(()).0,
        };
        app.discovery.admission.send_replace(Some(binding.clone()));
        tokio::time::pause();
        let mut watch = std::pin::pin!(app.watch_lan(app.media_server_setting(), stop.clone()));
        // Consume the first tick before adding a subscriber.
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut watch)
                .await
                .is_err()
        );
        binding
            .subscriptions
            .subscribe(
                Service::ConnectionManager,
                Subscribe {
                    sid: None,
                    callback: Some(&format!("<http://{address}/>")),
                    nt: Some("upnp:event"),
                    timeout: None,
                },
                address.ip(),
                std::time::Instant::now(),
                || Some("uuid:rename".into()),
            )
            .unwrap();
        let mut renamed = app.settings();
        renamed.explicit.dlna_name = Some("Renamed".into());
        app.set_settings(renamed);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut watch)
                .await
                .is_err()
        );
        // ConnectionManager has a single initial event. It must still be due.
        assert_eq!(
            binding
                .subscriptions
                .due(0, "", std::time::Instant::now())
                .len(),
            1
        );
        stop.cancel();
        watch.await;
        app.close_store().await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn worker_exit_interrupts_a_stalled_callback_before_the_next_tick() {
        use std::net::Ipv4Addr;
        use torrplay_dlna::gena::{Service, Subscribe};

        let directory = tempfile::tempdir().unwrap();
        let (store, mut contents) = Store::open(directory.path()).unwrap();
        contents.settings.explicit.dlna_enabled = Some(true);
        let app = App::new(Arc::new(FakeEngine::new()), store)
            .with_platform(crate::Platform::Android(Arc::new(Blocked)))
            .with_settings(contents.settings)
            .with_media_server(torrplay_dlna::description::Device {
                uuid: "test".into(),
                version: "1".into(),
            });
        app.restore(Vec::new()).await.unwrap();
        let callback = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = callback.local_addr().unwrap();
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut config = Config::new("test".into(), "location".into(), Ipv4Addr::LOCALHOST);
        config.interface = None;
        config.bind = std::net::SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
        config.announce_to = peer.local_addr().unwrap();
        // Stop only the worker while the HTTP listener remains authorized.
        let listener = CancellationToken::new();
        let worker = listener.child_token();
        {
            let mut session = app.discovery.session.lock().await;
            session.binding = Some((address, "lo".into(), worker.clone()));
            let attempt = Attempt {
                socket: Announcer::prepare(config, None).unwrap(),
                lock: Multicast(None),
            };
            session.activate(&app, attempt).await;
        }
        let binding = app.dlna_binding().unwrap();
        binding
            .subscriptions
            .subscribe(
                Service::ContentDirectory,
                Subscribe {
                    sid: None,
                    callback: Some(&format!("<http://{address}/>")),
                    nt: Some("upnp:event"),
                    timeout: None,
                },
                address.ip(),
                std::time::Instant::now(),
                || Some("uuid:test".into()),
            )
            .unwrap();
        let mut status = app.discovery_sender().subscribe();
        let watch = app.watch_lan(app.media_server_setting(), listener.clone());
        let observe = async {
            let (_stalled, _) = callback.accept().await.unwrap();
            worker.cancel();
            status.changed().await.unwrap();
            assert_eq!(*status.borrow(), Discovery::Failed);
            assert!(binding.owner.retired());
            assert!(app.dlna_binding().is_none());
            listener.cancel();
        };
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(watch, observe)
        })
        .await
        .unwrap();
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn description_waits_for_initial_announcement_publication() {
        use axum::{
            body::Body,
            extract::ConnectInfo,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;

        let directory = tempfile::tempdir().unwrap();
        let (store, mut contents) = Store::open(directory.path()).unwrap();
        contents.settings.explicit.dlna_enabled = Some(true);
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(Arc::new(Blocked)))
                .with_settings(contents.settings)
                .with_media_server(torrplay_dlna::description::Device {
                    uuid: "test".into(),
                    version: "1".into(),
                }),
        );
        app.restore(Vec::new()).await.unwrap();
        let address = "192.168.0.12:8642".parse::<SocketAddr>().unwrap();
        let api = crate::lan_router(
            app.clone(),
            crate::LanBinding {
                address,
                owner: Default::default(),
                hosts: Default::default(),
            },
        );
        let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut session = app.discovery.session.lock().await;
        session.binding = Some((address, "lo".into(), CancellationToken::new()));
        for succeeds in [false, true] {
            let mut config = Config::new(
                "test".into(),
                "location".into(),
                std::net::Ipv4Addr::LOCALHOST,
            );
            config.interface = None;
            config.bind = "127.0.0.1:0".parse().unwrap();
            config.announce_to = if succeeds {
                peer.local_addr().unwrap()
            } else {
                "[::1]:1900".parse().unwrap()
            };
            let attempt = Attempt {
                socket: Announcer::prepare(config, None).unwrap(),
                lock: Multicast(None),
            };
            let (resume, wait) = tokio::sync::oneshot::channel();
            session.before_publication = Some(wait);
            let mut activate = std::pin::pin!(session.activate(&app, attempt));
            assert!(futures_util::poll!(&mut activate).is_pending());
            if succeeds {
                let mut packet = [0; 2048];
                let received = tokio::time::timeout(Duration::from_secs(2), peer.recv(&mut packet));
                tokio::select! {
                    _ = &mut activate => panic!("activation bypassed publication"),
                    result = received => { assert!(result.unwrap().unwrap()>0); }
                }
            }
            let mut request = std::pin::pin!(
                api.clone().oneshot(
                    Request::builder()
                        .uri("/dlna/description.xml")
                        .header("host", address.to_string())
                        .extension(ConnectInfo(address))
                        .body(Body::empty())
                        .unwrap()
                )
            );
            assert!(futures_util::poll!(&mut request).is_pending());
            assert!(app.admit_dlna().is_none());
            resume.send(()).unwrap();
            activate.await;
            let expected = if succeeds {
                StatusCode::OK
            } else {
                StatusCode::NOT_FOUND
            };
            assert_eq!(request.await.unwrap().status(), expected);
        }
        session.close(&app, Discovery::Disabled).await;
        drop(session);
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn committed_disable_interrupts_activation_before_publication() {
        use axum::http::StatusCode;
        for value in ["false", "null"] {
            let directory = tempfile::tempdir().unwrap();
            let (store, mut contents) = Store::open(directory.path()).unwrap();
            contents.settings.explicit.dlna_enabled = Some(true);
            let app = Arc::new(
                App::new(Arc::new(FakeEngine::new()), store)
                    .with_platform(crate::Platform::Android(Arc::new(Blocked)))
                    .with_settings(contents.settings)
                    .with_media_server(torrplay_dlna::description::Device {
                        uuid: "test".into(),
                        version: "1".into(),
                    }),
            );
            app.restore(Vec::new()).await.unwrap();
            let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let mut config = Config::new(
                "test".into(),
                "location".into(),
                std::net::Ipv4Addr::LOCALHOST,
            );
            config.interface = None;
            config.bind = "127.0.0.1:0".parse().unwrap();
            config.announce_to = peer.local_addr().unwrap();
            let attempt = Attempt {
                socket: Announcer::prepare(config, None).unwrap(),
                lock: Multicast(None),
            };
            let mut session = app.discovery.session.lock().await;
            session.binding = Some((
                "192.168.0.12:8642".parse().unwrap(),
                "lo".into(),
                CancellationToken::new(),
            ));
            let (_hold, wait) = tokio::sync::oneshot::channel();
            session.before_publication = Some(wait);
            let mut activation = std::pin::pin!(async {
                session.activate(&app, attempt).await;
                assert!(session.worker.is_none());
                drop(session);
            });
            let mut packet = [0; 2048];
            tokio::select! {
                _ = &mut activation => panic!("unexpected publication"),
                result = peer.recv(&mut packet) => assert!(result.unwrap() > 0),
                () = tokio::time::sleep(Duration::from_secs(2)) => panic!("missing announcement"),
            }
            let patch = if value == "false" {
                r#"{"dlna_enabled":false}"#
            } else {
                r#"{"dlna_enabled":null}"#
            };
            let mut admission = app.discovery.admission.subscribe();
            tokio::time::timeout(Duration::from_secs(2), async {
                app.store().fail_writes(true);
                assert_eq!(
                    settings_patch(&app, patch).await,
                    StatusCode::INTERNAL_SERVER_ERROR
                );
                app.store().fail_writes(false);
                assert!(futures_util::poll!(&mut activation).is_pending());
                let (_, result) = tokio::join!(activation, settings_patch(&app, patch));
                assert_eq!(result, StatusCode::OK);
            })
            .await
            .unwrap();
            assert!(!app.confirms_dlna(true));
            assert!(admission.borrow_and_update().is_none());
            assert_eq!(*app.discovery.status.borrow(), Discovery::Disabled);
            app.close_store().await.unwrap();
        }
    }

    #[tokio::test]
    async fn disabling_waits_for_old_responses_and_deliveries_before_reuse() {
        check_teardown(false).await;
    }

    #[tokio::test]
    async fn retry_reaps_a_failed_worker_without_blocking_unrelated_writes() {
        check_teardown(true).await;
    }

    async fn check_teardown(worker_exits: bool) {
        use axum::{
            body::Body,
            extract::ConnectInfo,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;

        let directory = tempfile::tempdir().unwrap();
        let (store, mut contents) = Store::open(directory.path()).unwrap();
        contents.settings.explicit.dlna_enabled = Some(true);
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(Arc::new(Blocked)))
                .with_settings(contents.settings)
                .with_media_server(torrplay_dlna::description::Device {
                    uuid: "test".into(),
                    version: "1".into(),
                }),
        );
        app.restore(Vec::new()).await.unwrap();
        let address = "192.168.0.12:8642".parse::<SocketAddr>().unwrap();
        let stop = CancellationToken::new();
        app.discovery.admission.send_replace(Some(Admission {
            address,
            device: "test".into(),
            stop: stop.clone(),
            owner: Default::default(),
            subscriptions: Default::default(),
            active: watch::channel(()).0,
        }));
        let api = crate::lan_router(
            app.clone(),
            crate::LanBinding {
                address,
                owner: Default::default(),
                hosts: Default::default(),
            },
        );
        let read = || {
            api.clone().oneshot(
                Request::builder()
                    .uri("/dlna/description.xml")
                    .header("host", "localhost:8642")
                    .extension(ConnectInfo(address))
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let response = read().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let description = axum::body::to_bytes(read().await.unwrap().into_body(), 65536)
            .await
            .unwrap();
        assert!(
            std::str::from_utf8(&description)
                .unwrap()
                .contains(&format!("<URLBase>http://{address}/</URLBase>"))
        );
        let (_, delivery) = app.admit_dlna().unwrap();
        let patch = |body: &'static str| {
            let api = api.clone();
            async move {
                let request = || {
                    Request::builder()
                        .uri("/api/v1/settings")
                        .header("host", address.to_string())
                        .extension(ConnectInfo(address))
                };
                let settings = api
                    .clone()
                    .oneshot(request().body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                api.oneshot(
                    request()
                        .method("PATCH")
                        .header("if-match", &settings.headers()["etag"])
                        .header("content-type", "application/merge-patch+json")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap()
            }
        };
        let failure = CancellationToken::new();
        let lane = if worker_exits {
            // Keep the supervisor out of this race. The retry must notice
            // a worker that exited while it was waiting for the write lane.
            let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let mut config = Config::new(
                "test".into(),
                "location".into(),
                std::net::Ipv4Addr::LOCALHOST,
            );
            config.interface = None;
            config.bind = "127.0.0.1:0".parse().unwrap();
            config.announce_to = peer.local_addr().unwrap();
            let worker = Announcer::prepare(config, None)
                .unwrap()
                .activate(failure.clone())
                .await
                .unwrap();
            app.discovery.session.lock().await.worker = Some((worker, Multicast(None)));
            Some(app.write_lane().await)
        } else {
            None
        };
        if !worker_exits {
            // A running session may be held by a retry checking permission.
            // Disable must not commit behind its back or share its worker.
            app.discovery.status.send_replace(Discovery::Running);
            let retry = app.discovery.session.lock().await;
            let mut disable = std::pin::pin!(patch(r#"{"dlna_enabled":false}"#));
            assert!(futures_util::poll!(&mut disable).is_pending());
            assert!(app.confirms_dlna(true));
            drop(retry);
        }
        let paused = (!worker_exits).then(|| app.store().pause_next_write());
        let mut close = std::pin::pin!(patch(if worker_exits {
            r#"{"dlna_enabled":true}"#
        } else {
            r#"{"dlna_enabled":false}"#
        }));
        if worker_exits {
            assert!(futures_util::poll!(&mut close).is_pending());
            assert!(app.discovery.session.try_lock().is_err());
            failure.cancel();
        }
        drop(lane);
        if let Some(paused) = paused {
            let resume = tokio::select! {
                resume = paused => resume.unwrap(),
                early = &mut close => panic!("preference change skipped storage: {early:?}"),
            };
            assert!(!app.confirms_dlna(true));
            assert!(!app.confirms_dlna(false));
            resume.send(()).unwrap();
        }
        tokio::select! {
            () = stop.cancelled() => {},
            early = &mut close => panic!("teardown skipped outstanding responses: {early:?}"),
            () = tokio::time::sleep(Duration::from_secs(2)) => panic!("teardown did not close admission"),
        }
        assert_eq!(read().await.unwrap().status(), StatusCode::NOT_FOUND);
        // The saved switch is observable during an unrelated drain.
        assert!(app.confirms_dlna(worker_exits));
        assert!(!app.confirms_dlna(!worker_exits));
        let mut retry = std::pin::pin!(patch(r#"{"dlna_enabled":true}"#));
        assert!(futures_util::poll!(&mut retry).is_pending());
        let mut second = std::pin::pin!(patch(r#"{"dlna_enabled":true}"#));
        assert!(futures_util::poll!(&mut second).is_pending());
        // The previous patch is still retiring DLNA. Other settings must
        // not wait for its session lock or for the library write lane.
        let edit = tokio::time::timeout(Duration::from_secs(2), patch(r#"{"log_level":"debug"}"#))
            .await
            .unwrap();
        assert_eq!(edit.status(), StatusCode::OK);
        drop(delivery);
        assert!(futures_util::poll!(&mut close).is_pending());
        drop(response);
        let result = tokio::time::timeout(Duration::from_secs(1), close)
            .await
            .unwrap();
        if worker_exits {
            assert_eq!(result.status(), StatusCode::PRECONDITION_FAILED);
        } else {
            assert_eq!(result.status(), StatusCode::OK);
            assert_ne!(result.headers()["etag"], edit.headers()["etag"]);
        }
        // The unrelated edit invalidated the ETag while retry was queued.
        let (first, second) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(retry, second)
        })
        .await
        .unwrap();
        for stale in [first, second] {
            assert_eq!(stale.status(), StatusCode::PRECONDITION_FAILED);
        }
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn restore_revokes_before_blocking_checkpoint_reset_and_waits_for_it() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct Device {
            revoked: AtomicBool,
            started: tokio::sync::mpsc::Sender<(bool, std::thread::ThreadId)>,
            refreshed: tokio::sync::mpsc::Sender<(bool, Option<u64>)>,
            app: std::sync::OnceLock<std::sync::Weak<App<FakeEngine>>>,
            release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        }
        impl MobileServices for Device {
            fn multicast(&self, _: bool) -> bool {
                false
            }
            fn backup_headroom_mib(&self) -> Option<usize> {
                Some(64)
            }
            fn revoke_media_grants(&self) {
                self.revoked.store(true, Ordering::Release);
            }
            fn reset_checkpoints(&self) {
                self.started
                    .try_send((
                        self.revoked.load(Ordering::Acquire),
                        std::thread::current().id(),
                    ))
                    .unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
            fn library_replaced(&self, remote: bool) {
                let app = self.app.get().unwrap().upgrade().unwrap();
                self.refreshed
                    .try_send((remote, app.settings().explicit.cache_capacity_bytes))
                    .unwrap();
            }
        }

        let (refreshed, mut receipt) = tokio::sync::mpsc::channel(1);
        let (started, mut observe) = tokio::sync::mpsc::channel(1);
        let (release, wait) = std::sync::mpsc::channel();
        let device = Arc::new(Device {
            app: Default::default(),
            refreshed,
            revoked: AtomicBool::new(false),
            started,
            release: std::sync::Mutex::new(wait),
        });
        let directory = tempfile::tempdir().unwrap();
        let (store, _) = Store::open(directory.path()).unwrap();
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(device.clone())),
        );
        assert!(device.app.set(Arc::downgrade(&app)).is_ok());
        app.restore(Vec::new()).await.unwrap();
        let stop = CancellationToken::new();
        app.discovery.admission.send_replace(Some(Admission {
            address: "192.168.0.12:8642".parse().unwrap(),
            device: "test".into(),
            stop: stop.clone(),
            owner: Default::default(),
            subscriptions: Default::default(),
            active: watch::channel(()).0,
        }));
        let (_, lease) = app.admit_dlna().unwrap();
        let capacity = 128 << 20;
        let replacement = crate::backup::Restored {
            torrents: vec![],
            explicit: torrplay_core::settings::Explicit {
                cache_capacity_bytes: Some(capacity),
                ..Default::default()
            },
            profiles: vec![],
            progress: vec![],
            titles: vec![],
            temporary_progress: vec![],
            dismissals: vec![],
        };
        let owner = TransferOwner::default();
        let mut restore = std::pin::pin!(owner.scope(app.restore_backup(
            replacement,
            Box::new(|_| unreachable!()),
            None
        )));
        let (revoked, worker) = tokio::select! {
            ready = observe.recv() => ready.unwrap(),
            early = &mut restore => panic!("published before checkpoint cleanup: {early:?}"),
            () = tokio::time::sleep(Duration::from_secs(3)) => panic!("checkpoint reset did not start"),
        };
        assert!(revoked && stop.is_cancelled());
        assert_ne!(worker, std::thread::current().id());
        assert!(app.admit_dlna().is_none());
        assert!(futures_util::poll!(&mut restore).is_pending());
        release.send(()).unwrap();
        assert!(receipt.try_recv().is_err());
        drop(lease);
        restore.await.unwrap();
        assert_eq!(receipt.try_recv().unwrap(), (true, Some(capacity)));
        app.settle_lifecycle().await;
        app.close_store().await.unwrap();
    }

    #[tokio::test]
    async fn listener_start_waits_for_restore_publication_before_using_the_preference() {
        let directory = tempfile::tempdir().unwrap();
        let (store, mut contents) = Store::open(directory.path()).unwrap();
        contents.settings.explicit.dlna_enabled = Some(true);
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(Arc::new(Blocked)))
                .with_settings(contents.settings),
        );
        app.restore(Vec::new()).await.unwrap();
        let replacement = crate::backup::Restored {
            torrents: vec![],
            explicit: Default::default(),
            profiles: vec![],
            progress: vec![],
            titles: vec![],
            temporary_progress: vec![],
            dismissals: vec![],
        };

        // Pause the replacement after it has excluded conflicting operations
        // but before the new settings are visible.
        let lane = app.write_lane().await;
        let mut restore =
            std::pin::pin!(app.restore_backup(replacement, Box::new(|_| unreachable!()), None));
        assert!(futures_util::poll!(&mut restore).is_pending());
        tokio::time::timeout(Duration::from_secs(2), async {
            while app.lifecycle().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let stop = CancellationToken::new();
        let session = app
            .clone()
            .bind_lan(
                "192.168.0.12:8642".parse().unwrap(),
                "test".into(),
                stop.clone(),
                None,
            )
            .await
            .unwrap();
        // Exercise discovery ticks while the engine is still ready.
        // Preparing the old preference would report multicast failure.
        tokio::time::pause();
        let mut session = std::pin::pin!(session);
        assert!(futures_util::poll!(&mut session).is_pending());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(futures_util::poll!(&mut session).is_pending());
        assert_eq!(
            app.discovery_status().await.status,
            SystemDlnaStatus::Starting
        );
        tokio::time::resume();
        let observe = async {
            drop(lane);
            restore.await.unwrap();
            app.settle_lifecycle().await;
            assert_eq!(
                app.discovery_status().await.status,
                SystemDlnaStatus::Disabled
            );
            stop.cancel();
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(session, observe)
        })
        .await
        .unwrap();
        app.close_store().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_activation_keeps_the_preference_until_explicit_disable() {
        let directory = tempfile::tempdir().unwrap();
        let (store, mut contents) = Store::open(directory.path()).unwrap();
        contents.settings.explicit.dlna_enabled = Some(true);
        let app = Arc::new(
            App::new(Arc::new(FakeEngine::new()), store)
                .with_platform(crate::Platform::Android(Arc::new(Blocked)))
                .with_settings(contents.settings)
                .with_media_server(torrplay_dlna::description::Device {
                    uuid: "test".into(),
                    version: "1".into(),
                }),
        );
        app.restore(Vec::new()).await.unwrap();
        app.engine()
            .set_readiness(torrplay_core::lifecycle::Readiness::Unavailable { retry_after: None });
        assert_eq!(
            app.discovery_status().await.reason,
            Some(DlnaDiscoveryReason::LanInactive)
        );
        let mut status = app.discovery_sender().subscribe();
        let stop = CancellationToken::new();
        let session = app
            .clone()
            .bind_lan(
                "192.168.0.12:8642".parse().unwrap(),
                "test".into(),
                stop.clone(),
                None,
            )
            .await
            .unwrap();
        // The worker has not yet been polled. A queued first settings
        // request must already see the approved binding.
        assert!(app.discovery.session.lock().await.verify().is_ok());
        assert_eq!(
            app.discovery_status().await.status,
            SystemDlnaStatus::Starting
        );
        let observe = async {
            status.changed().await.unwrap();
            assert_eq!(
                app.discovery_status().await.status,
                SystemDlnaStatus::Starting
            );
            app.engine()
                .set_readiness(torrplay_core::lifecycle::Readiness::Ready);
            status.changed().await.unwrap();
            assert_eq!(
                app.discovery_status().await.reason,
                Some(DlnaDiscoveryReason::MulticastUnavailable)
            );
            assert!(app.dlna_binding().is_none());
            assert!(app.settings().explicit.effective().dlna_enabled);
            stop.cancel();
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(session, observe)
        })
        .await
        .unwrap();
        assert_eq!(
            app.discovery_status().await.reason,
            Some(DlnaDiscoveryReason::LanInactive)
        );
        let mut saved = app.settings();
        saved.explicit.dlna_enabled = Some(false);
        app.set_settings(saved);
        assert_eq!(
            app.discovery_status().await.status,
            SystemDlnaStatus::Disabled
        );
        app.close_store().await.unwrap();
    }
}
