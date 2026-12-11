// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The limited remote playback command set, shared by the native transports.

use super::playback::{PlaybackAuthorization, Player, api_client};
use super::{ApprovalLease, approval_lease, origin};
use crate::player_choice::{self, Player as Choice, PreferenceStore};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::async_runtime::JoinHandle;
use tauri::{AppHandle, Manager, Url};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch};
use torrplay_api::NativePlaybackSession;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) const WEBKIT_SCRIPT: &str = r#"
    if (window === window.top) {
        window.addEventListener('torrplay-remote-player-discover', () => {
            window.dispatchEvent(new Event('torrplay-remote-player-ready'));
        });
        window.addEventListener('torrplay-remote-player-request', event => {
            if (typeof event.detail === 'string' && event.detail.length <= 4096)
                window.webkit.messageHandlers.torrplayRemotePlayer.postMessage(event.detail);
        });
    }
"#;

const SESSION: &str = "/api/v1/native-playback-sessions";
pub(super) const CURRENT: &str = "/api/v1/native-playback-sessions/current";

pub(super) fn response_script(id: &str, result: Result<Value>) -> Result<String> {
    // Only expose the required format, never local paths or OS errors.
    let error = result
        .as_ref()
        .err()
        .and_then(player_choice::settings_version_error);
    let response = serde_json::to_string(&json!({
        "id": id, "ok": result.is_ok(), "value": result.ok(), "error": error
    }))?;
    Ok(format!(
        "window.dispatchEvent(new CustomEvent('torrplay-remote-player-response', {{detail: {}}}))",
        serde_json::to_string(&response)?
    ))
}

#[derive(Deserialize)]
pub(super) struct Message {
    pub(super) id: String,
    #[serde(flatten)]
    pub(super) command: Command,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Command {
    Options {},
    Set {
        player: Choice,
    },
    Reserve {
        grant: String,
        generation: u64,
        deadline_unix_ms: u64,
    },
    Prepare {
        reservation: u64,
    },
    Status {
        reservation: u64,
    },
    Accept {
        reservation: u64,
    },
    Skip {
        reservation: u64,
    },
    Cancel {
        reservation: u64,
    },
    Invalidate {
        sign_out: bool,
    },
    Stop {},
}

// Include time spent delivering the IPC message and exchanging the grant.
fn check_handoff_deadline(deadline_unix_ms: u64, now: SystemTime) -> Result<()> {
    ensure!(
        now.duration_since(UNIX_EPOCH)?.as_millis() < u128::from(deadline_unix_ms),
        "the playback handoff expired"
    );
    Ok(())
}

struct Reservation {
    id: u64,
    deadline: Instant,
    session: Option<(NativePlaybackSession, PlaybackAuthorization)>,
    approval: ApprovalLease,
}

#[derive(Default)]
struct Pending {
    document: u64,
    generation: u64,
    exchange: Option<oneshot::Sender<Result<Value>>>,
    reservation: Option<Reservation>,
    workers: Vec<JoinHandle<()>>,
}

impl Pending {
    fn start_exchange(&mut self) -> Result<oneshot::Receiver<Result<Value>>> {
        ensure!(self.reservation.is_none(), "a native launch is pending");
        ensure!(self.exchange.is_none(), "a grant exchange is pending");
        self.workers.retain(|task| !task.inner().is_finished());
        // Repeated invalidations must not queue unlimited response cleanup.
        ensure!(self.workers.len() < 8, "too many outstanding handoffs");
        let (sender, reply) = oneshot::channel();
        self.exchange = Some(sender);
        Ok(reply)
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.exchange.take();
    }

    fn navigate(&mut self) {
        self.document = self.document.wrapping_add(1);
        self.invalidate();
    }

    fn dispatch<T>(&mut self, generation: u64, command: impl FnOnce(&mut Self) -> T) -> Result<T> {
        self.check(generation)?;
        Ok(command(self))
    }

    fn check(&self, generation: u64) -> Result<()> {
        ensure!(
            generation == self.generation,
            "the playback request changed"
        );
        Ok(())
    }
}

// Admit before spawning. Slow settings writes cannot crowd out playback or shutdown.
struct CommandLimits {
    settings: Arc<Semaphore>,
    playback: Arc<Semaphore>,
    control: Arc<Semaphore>,
}

impl Default for CommandLimits {
    fn default() -> Self {
        Self {
            settings: Arc::new(Semaphore::new(4)),
            playback: Arc::new(Semaphore::new(8)),
            control: Arc::new(Semaphore::new(4)),
        }
    }
}

impl CommandLimits {
    fn admit(&self, command: &Command) -> Option<OwnedSemaphorePermit> {
        let slots = match command {
            Command::Options {} | Command::Set { .. } => &self.settings,
            Command::Stop {} | Command::Invalidate { .. } | Command::Cancel { .. } => &self.control,
            _ => &self.playback,
        };
        slots.clone().try_acquire_owned().ok()
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PreferenceStatus {
    #[default]
    Ready,
    Incompatible(u32),
    Unavailable,
}

impl PreferenceStatus {
    // Polls retry failed loads. Log only when entering a new failure state.
    fn update(&mut self, error: Option<&anyhow::Error>) -> bool {
        let next = match error {
            None => Self::Ready,
            Some(error) => player_choice::required_player_settings_version(error)
                .map_or(Self::Unavailable, Self::Incompatible),
        };
        let changed = *self != next;
        *self = next;
        changed && next != Self::Ready
    }
}

pub(super) struct Bridge {
    limits: CommandLimits,
    app: AppHandle,
    own: Url,
    player: Arc<Player>,
    next_reservation: AtomicU64,
    available: AtomicBool,
    preference_status: Mutex<PreferenceStatus>,
    pending: Mutex<Pending>,
    handoff: tokio::sync::Mutex<()>,
    closing: watch::Sender<bool>,
}

impl Bridge {
    pub(super) fn new(app: &AppHandle, own: Url, player: Arc<Player>) -> Arc<Self> {
        Arc::new(Self {
            app: app.clone(),
            own,
            player,
            next_reservation: AtomicU64::new(0),
            available: Default::default(),
            preference_status: Mutex::default(),
            limits: CommandLimits::default(),
            pending: Mutex::default(),
            handoff: tokio::sync::Mutex::new(()),
            closing: watch::Sender::new(false),
        })
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn admit(&self, command: &Command) -> Option<(OwnedSemaphorePermit, u64, u64)> {
        let permit = self.limits.admit(command)?;
        let pending = self.pending();
        Some((permit, pending.document, pending.generation))
    }

    pub(super) fn current_document(&self, document: u64) -> bool {
        self.pending().document == document && !*self.closing.borrow()
    }

    fn for_command(&self, generation: u64) -> Result<std::sync::MutexGuard<'_, Pending>> {
        let pending = self.pending();
        ensure!(!*self.closing.borrow(), "the remote window is closing");
        pending.check(generation)?;
        Ok(pending)
    }

    pub(super) fn invalidate(&self, sign_out: bool) {
        let mut pending = self.pending();
        // Navigation invalidates replies too, even on a same-URL reload.
        // A profile change still needs its reply in the current document.
        pending.navigate();
        self.invalidate_playback(sign_out, &mut pending);
    }

    pub(super) fn begin_close(self: &Arc<Self>) -> Option<JoinHandle<()>> {
        let mut pending = self.pending();
        if self.closing.send_replace(true) {
            return None;
        }
        pending.navigate();
        self.discard(&mut pending);
        let workers = std::mem::take(&mut pending.workers);
        let handoff_pending = self.handoff.try_lock().is_err();
        if workers.iter().all(|task| task.inner().is_finished()) && !handoff_pending {
            return None;
        }
        let bridge = self.clone();
        Some(tauri::async_runtime::spawn(async move {
            for worker in workers {
                let _ = worker.await;
            }
            if handoff_pending {
                // Prepare can still own a credential after taking the reservation.
                drop(bridge.handoff.lock().await);
            }
        }))
    }

    fn invalidate_playback(
        &self,
        sign_out: bool,
        pending: &mut Pending,
    ) -> Option<tokio::sync::watch::Receiver<bool>> {
        let (_, ready) = self.player.delegated_state();
        self.discard(pending);
        if sign_out || !ready {
            return self.player.stop_delegated(false);
        }
        None
    }

    fn discard(&self, pending: &mut Pending) {
        if let Some(Reservation {
            session: Some((session, _authorization)),
            approval,
            ..
        }) = pending.reservation.take()
        {
            pending.workers.retain(|task| !task.inner().is_finished());
            pending.workers.push(self.revoke(session, approval));
        }
    }

    fn revoke(&self, session: NativePlaybackSession, approval: ApprovalLease) -> JoinHandle<()> {
        let own = self.own.clone();
        tauri::async_runtime::spawn(async move {
            if approval.check().is_ok()
                && let (Ok(client), Ok(endpoint)) = (api_client(), own.join(CURRENT))
            {
                tokio::select! {
                    biased;
                    () = approval.revoked() => {},
                    _ = client.delete(endpoint).bearer_auth(session.token).send() => {},
                }
            }
        })
    }

    async fn exchange_grant(
        self: &Arc<Self>,
        grant: String,
        generation: u64,
        deadline_unix_ms: u64,
    ) -> Result<Value> {
        self.for_command(generation).map(drop)?;
        check_handoff_deadline(deadline_unix_ms, SystemTime::now())?;
        ensure!(
            player_choice::configured_player().is_some(),
            "TorrPlayer is unavailable"
        );
        let approval = approval_lease(&self.app, &self.own)
            .map_err(|failure| anyhow::anyhow!(failure.message()))?;
        approval.check()?;
        let request = api_client()?
            .post(self.own.join(SESSION)?)
            .json(&json!({ "grant": grant }));
        let exchanged_at = tokio::time::Instant::now();
        let session = tokio::select! {
            biased;
            () = approval.revoked() => anyhow::bail!("remote playback approval was revoked"),
            reply = async { super::playback::json::<NativePlaybackSession>(request.send().await?).await } => reply?,
        };
        let result = self.reserve_playback(
            &session,
            &approval,
            exchanged_at,
            generation,
            deadline_unix_ms,
        );
        if let Ok(Some(reservation)) = result {
            return Ok(json!({ "reservation": reservation }));
        }
        let _ = self.revoke(session, approval).await;
        result.map(|_| json!({ "focused": true }))
    }

    fn reserve_playback(
        self: &Arc<Self>,
        session: &NativePlaybackSession,
        approval: &ApprovalLease,
        exchanged_at: tokio::time::Instant,
        generation: u64,
        deadline_unix_ms: u64,
    ) -> Result<Option<u64>> {
        let mut pending = self.pending();
        if generation != pending.generation || *self.closing.borrow() || approval.check().is_err() {
            anyhow::bail!("the playback request changed");
        }
        let authorization =
            PlaybackAuthorization::start(approval.clone(), &self.own, session, exchanged_at)?;
        authorization.check()?;
        check_handoff_deadline(deadline_unix_ms, SystemTime::now())?;
        if self.player.focus_delegated(session) {
            return Ok(None);
        }
        let id = self
            .next_reservation
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let observer = authorization.observer();
        let deadline = Instant::now() + Duration::from_secs(30);
        pending.reservation = Some(Reservation {
            id,
            deadline,
            session: Some((session.clone(), authorization)),
            approval: approval.clone(),
        });
        drop(pending);
        let weak = Arc::downgrade(self);
        tauri::async_runtime::spawn(async move {
            let discard = |unprepared_only: bool| {
                let Some(bridge) = weak.upgrade() else {
                    return;
                };
                let mut pending = bridge.pending();
                if pending.reservation.as_ref().is_some_and(|reservation| {
                    reservation.id == id && (!unprepared_only || reservation.session.is_some())
                }) {
                    bridge.discard(&mut pending);
                }
            };
            let revoked = PlaybackAuthorization::revoked(observer);
            tokio::pin!(revoked);
            if tokio::time::timeout_at(deadline.into(), &mut revoked)
                .await
                .is_err()
            {
                // Once Prepare owns the session, playback may take longer
                // than the window for claiming the reservation.
                discard(true);
                revoked.await;
            }
            discard(false);
        });
        Ok(Some(id))
    }

    fn options(&self, pending: &Pending) -> Value {
        let (active, ready) = self.player.delegated_state();
        let available = self.available.load(Ordering::Acquire);
        let store = self.app.try_state::<Arc<PreferenceStore>>();
        let (player, revision) = store
            .as_ref()
            .map(|store| store.remote(&origin(&self.own), available))
            .unwrap_or((Choice::BuiltIn, 0));
        let mut options = json!({
            "player": player, "generation": pending.generation,
            "preferences_revision": revision, "torrplay": available,
            "torrplayer_buffer": "standard", "installed": null,
            "installed_configured": false, "installed_active": false,
            "installed_starting": false, "external": active, "torrplay_active": active && ready,
            "launch_pending": active && !ready, "torrplay_starting": active && !ready,
            "recovery_pending": false, "unconfirmed": false,
        });
        if store.is_none()
            && let PreferenceStatus::Incompatible(required) = *self
                .preference_status
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        {
            options["required_player_settings_version"] = json!(required);
        }
        options
    }

    pub(super) async fn command(
        self: &Arc<Self>,
        command: Command,
        generation: u64,
    ) -> Result<Value> {
        ensure!(!*self.closing.borrow(), "the remote window is closing");
        match command {
            Command::Options {} => {
                let bridge = self.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    let error = PreferenceStore::shared(&bridge.app).err();
                    if bridge
                        .preference_status
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .update(error.as_ref())
                    {
                        tracing::warn!("could not load remote player preferences");
                    }
                    bridge.available.store(
                        player_choice::configured_player().is_some(),
                        Ordering::Release,
                    );
                })
                .await?;
                Ok(self.options(&self.pending()))
            }
            Command::Set { player } => {
                let bridge = self.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    PreferenceStore::shared(&bridge.app)?.set_remote(
                        origin(&bridge.own),
                        player,
                        || bridge.for_command(generation).map(drop),
                    )
                })
                .await??;
                Ok(self.options(&*self.for_command(generation)?))
            }
            Command::Invalidate { sign_out } => {
                let stopped = self.pending().dispatch(generation, |pending| {
                    pending.invalidate();
                    self.invalidate_playback(sign_out, pending)
                })?;
                if let Some(mut stopped) = stopped
                    && sign_out
                {
                    tokio::time::timeout(
                        Duration::from_secs(10),
                        stopped.wait_for(|stopped| *stopped),
                    )
                    .await
                    .context("waiting for TorrPlayer to stop")?
                    .context("TorrPlayer stopped without confirming shutdown")?;
                }
                Ok(self.options(&self.pending()))
            }
            Command::Stop {} => {
                let stopped = self
                    .pending()
                    .dispatch(generation, |_| self.player.stop_delegated(true))?;
                Player::wait_for_finish(stopped).await?;
                Ok(self.options(&self.pending()))
            }
            Command::Reserve {
                grant,
                generation: expected,
                deadline_unix_ms,
            } => {
                check_handoff_deadline(deadline_unix_ms, SystemTime::now())?;
                ensure!(expected == generation, "the playback request changed");
                let reply = {
                    let mut pending = self.for_command(generation)?;
                    let _prepare = self.handoff.try_lock().context("a handoff is pending")?;
                    let reply = pending.start_exchange()?;
                    let bridge = self.clone();
                    // Invalidation releases the caller immediately. Drain any
                    // already-sent POST so its late credential can be revoked.
                    pending
                        .workers
                        .push(tauri::async_runtime::spawn(async move {
                            let result = bridge
                                .exchange_grant(grant, generation, deadline_unix_ms)
                                .await;
                            let mut pending = bridge.pending();
                            if pending.generation == generation
                                && let Some(reply) = pending.exchange.take()
                            {
                                let _ = reply.send(result);
                            }
                        }));
                    reply
                };
                reply.await.context("the playback request changed")?
            }
            Command::Prepare { reservation } => {
                let _handoff = self.handoff.try_lock().context("a handoff is pending")?;
                let ((session, authorization), approval, stopped) = {
                    let mut pending = self.for_command(generation)?;
                    let pending = pending
                        .reservation
                        .as_mut()
                        .filter(|pending| {
                            pending.id == reservation && Instant::now() < pending.deadline
                        })
                        .context("the playback reservation expired")?;
                    pending.approval.check()?;
                    let session = pending
                        .session
                        .take()
                        .context("the playback reservation was prepared already")?;
                    (
                        session,
                        pending.approval.clone(),
                        self.player.stop_delegated(true),
                    )
                };
                let mut closing = self.closing.subscribe();
                let result = tokio::select! {
                    biased;
                    _ = closing.wait_for(|closing| *closing) => {
                        Err(anyhow::anyhow!("the remote window is closing"))
                    }
                    () = PlaybackAuthorization::revoked(authorization.observer()) => {
                        Err(anyhow::anyhow!("remote playback authorization expired"))
                    }
                    result = Player::wait_for_finish(stopped) => result,
                };
                let result = result.and_then(|()| {
                    let pending = self.for_command(generation)?;
                    ensure!(
                        pending.reservation.as_ref().is_some_and(|pending| {
                            pending.id == reservation && Instant::now() < pending.deadline
                        }),
                        "the playback request changed"
                    );
                    approval.check()?;
                    authorization.check()?;
                    self.player
                        .play_delegated(reservation, session.clone(), authorization)
                });
                if let Err(error) = result {
                    self.pending()
                        .reservation
                        .take_if(|pending| pending.id == reservation);
                    let _ = self.revoke(session, approval).await;
                    return Err(error);
                }
                Ok(self.options(&self.pending()))
            }
            Command::Status { reservation } => {
                let mut pending = self.for_command(generation)?;
                let current = pending
                    .reservation
                    .as_ref()
                    .filter(|pending| pending.id == reservation)
                    .context("the playback reservation changed")?;
                if current.session.is_some() {
                    return Ok(json!({"active": false, "ready": false}));
                }
                let (active, ready, preload) = self.player.preparation_status(reservation);
                // Keep cancellation scoped to this launch until the page receives readiness.
                if !active {
                    pending.reservation.take();
                }
                Ok(json!({"active": active, "ready": ready, "preload": preload}))
            }
            Command::Accept { reservation } => {
                let mut pending = self.for_command(generation)?;
                ensure!(
                    pending.reservation.as_ref().is_some_and(
                        |current| current.id == reservation && current.session.is_none()
                    ) && self.player.preparation_status(reservation).1,
                    "the launch is no longer ready"
                );
                let options = self.options(&pending);
                pending.reservation.take();
                Ok(options)
            }
            Command::Skip { reservation } => {
                let pending = self.for_command(generation)?;
                ensure!(
                    pending.reservation.as_ref().is_some_and(
                        |pending| pending.id == reservation && pending.session.is_none()
                    ),
                    "the playback reservation changed"
                );
                self.player.skip_delegated_preload(reservation);
                Ok(Value::Null)
            }
            Command::Cancel { reservation } => {
                let mut pending = self.for_command(generation)?;
                ensure!(
                    pending
                        .reservation
                        .as_ref()
                        .is_some_and(|pending| pending.id == reservation),
                    "the playback reservation changed"
                );
                self.discard(&mut pending);
                self.player.cancel_reservation(reservation);
                Ok(Value::Null)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saturated_settings_and_playback_leave_room_for_stop_and_sign_out() {
        let limits = CommandLimits::default();
        let set = Command::Set {
            player: Choice::Torrplay,
        };
        let status = Command::Status { reservation: 1 };
        let fill = |command: &Command| {
            let permits: Vec<_> = (0..32).map_while(|_| limits.admit(command)).collect();
            assert!(!permits.is_empty() && permits.len() < 32);
            permits
        };
        let edits = fill(&set);
        assert!(limits.admit(&Command::Options {}).is_none());
        let _playback = fill(&status);
        let _stop = limits.admit(&Command::Stop {}).unwrap();
        let _sign_out = limits
            .admit(&Command::Invalidate { sign_out: true })
            .unwrap();
        let _cancel = fill(&Command::Cancel { reservation: 1 });
        assert!(limits.admit(&Command::Stop {}).is_none());
        drop(edits);
        assert!(limits.admit(&set).is_some());
    }

    #[test]
    fn preference_polls_report_each_failure_once_until_recovery() {
        let incompatible = crate::preferences::check_version(b"{}", "player.json", 1)
            .expect_err("unversioned settings");
        let mut status = PreferenceStatus::default();
        assert!(status.update(Some(&incompatible)));
        assert!(!status.update(Some(&incompatible)));
        assert!(matches!(status, PreferenceStatus::Incompatible(1)));
        let unavailable = anyhow::anyhow!("private path");
        assert!(status.update(Some(&unavailable)));
        assert!(matches!(status, PreferenceStatus::Unavailable));
        assert!(!status.update(Some(&unavailable)));
        assert!(!status.update(None));
        assert!(matches!(status, PreferenceStatus::Ready));
        assert!(status.update(Some(&incompatible)));
    }

    #[test]
    fn incompatible_settings_report_the_version_without_exposing_local_errors() -> Result<()> {
        let error = crate::preferences::check_version(b"{}", "player.json", 1)
            .expect_err("unversioned settings")
            .context("private path");
        let script = response_script("test", Err(error))?;
        assert!(script.contains("required_player_settings_version"));
        assert!(!script.contains("private path"));
        let generic = response_script("test", Err(anyhow::anyhow!("private path")))?;
        assert!(!generic.contains("required_player_settings_version"));
        assert!(!generic.contains("private path"));
        Ok(())
    }

    #[test]
    fn parameterless_commands_reject_unexpected_fields() {
        for action in ["options", "stop"] {
            let mut message = json!({"id":"test", "action":action});
            assert!(serde_json::from_value::<Message>(message.clone()).is_ok());
            message["reservation"] = json!(77);
            assert!(serde_json::from_value::<Message>(message).is_err());
        }
    }

    #[test]
    fn grant_exchange_must_finish_before_the_web_handoff_expires() {
        let start = UNIX_EPOCH + Duration::from_secs(14);
        assert!(check_handoff_deadline(15_000, start).is_ok());
        assert!(check_handoff_deadline(15_000, start + Duration::from_secs(1)).is_err());
        assert!(check_handoff_deadline(15_000, start + Duration::from_secs(5)).is_err());
    }

    #[test]
    fn invalidation_cancels_an_exchange_without_blocking_its_replacement() {
        for reload in [false, true] {
            let mut pending = Pending::default();
            let generation = pending.generation;
            let mut old = pending.start_exchange().unwrap();
            assert!(pending.start_exchange().is_err());
            if reload {
                pending.navigate();
            } else {
                pending.invalidate();
            }
            let replacement = pending.start_exchange().unwrap();
            assert!(matches!(
                old.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            ));
            assert!(pending.check(generation).is_err());
            drop(old);
            assert!(pending.start_exchange().is_err());
            drop(replacement);
            pending.invalidate();
            assert!(pending.start_exchange().is_ok());
        }
    }

    #[test]
    fn reload_rejects_queued_commands_and_replies_even_at_the_same_url() {
        let mut pending = Pending::default();
        let document = pending.document;
        let queued = pending.generation;
        pending.navigate();
        let mut playing = true;
        assert!(pending.dispatch(queued, |_| playing = false).is_err());
        assert!(playing, "the previous document cannot stop a ready player");
        assert_ne!(pending.document, document);
        pending
            .dispatch(pending.generation, |_| playing = false)
            .unwrap();
        assert!(!playing);
    }
}
