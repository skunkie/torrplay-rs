// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The limited remote playback command set, shared by the native transports.

use super::playback::{Player, api_client};
use super::{ApprovalLease, approval_lease, origin};
use crate::player_choice::{self, Player as Choice};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Url};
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
const CURRENT: &str = "/api/v1/native-playback-sessions/current";

pub(super) fn response_script(id: u64, result: Result<Value>) -> Result<String> {
    let response =
        serde_json::to_string(&json!({"id": id, "ok": result.is_ok(), "value": result.ok()}))?;
    Ok(format!(
        "window.dispatchEvent(new CustomEvent('torrplay-remote-player-response', {{detail: {}}}))",
        serde_json::to_string(&response)?
    ))
}

#[derive(Deserialize)]
pub(super) struct Message {
    pub(super) id: u64,
    #[serde(flatten)]
    pub(super) command: Command,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Command {
    Options,
    Set { player: Choice },
    Reserve { grant: String, generation: u64 },
    Prepare { reservation: u64 },
    Status { reservation: u64 },
    Skip { reservation: u64 },
    Cancel { reservation: u64 },
    Invalidate { sign_out: bool },
    Stop,
}

struct Reservation {
    id: u64,
    deadline: Instant,
    session: Option<NativePlaybackSession>,
    approval: ApprovalLease,
}

pub(super) struct Bridge {
    app: AppHandle,
    own: Url,
    player: Arc<Player>,
    pub(super) generation: AtomicU64,
    revision: AtomicU64,
    reservation: Mutex<Option<Reservation>>,
    exchanging: tokio::sync::Mutex<()>,
}

impl Bridge {
    pub(super) fn new(app: &AppHandle, own: Url, player: Arc<Player>) -> Arc<Self> {
        Arc::new(Self {
            app: app.clone(),
            own,
            player,
            generation: AtomicU64::new(0),
            revision: AtomicU64::new(0),
            reservation: Mutex::default(),
            exchanging: tokio::sync::Mutex::new(()),
        })
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, Option<Reservation>> {
        self.reservation
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn invalidate(&self, sign_out: bool) {
        self.invalidate_playback(sign_out);
    }

    fn invalidate_playback(&self, sign_out: bool) -> Option<tokio::sync::watch::Receiver<bool>> {
        self.generation.fetch_add(1, Ordering::AcqRel);
        let (_, started) = self.player.delegated_state();
        let reservation = self.pending().take();
        if let Some(Reservation {
            session: Some(session),
            approval,
            ..
        }) = reservation
        {
            self.revoke(session, approval);
        }
        if sign_out || !started {
            return self.player.stop_delegated(false);
        }
        None
    }

    fn revoke(&self, session: NativePlaybackSession, approval: ApprovalLease) {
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
        });
    }

    fn options(&self, choice: Option<Choice>) -> Result<Value> {
        let (active, started) = self.player.delegated_state();
        let available = player_choice::configured_player().is_some();
        let player = player_choice::remote_preference(&self.app, &origin(&self.own), choice)?;
        Ok(json!({
            "player": player, "generation": self.generation.load(Ordering::Acquire),
            "preferences_revision": self.revision.load(Ordering::Acquire), "torrplay": available,
            "torrplayer_buffer": "standard", "installed": null,
            "installed_configured": false, "installed_active": false,
            "installed_starting": false, "external": active, "torrplay_active": active && started,
            "launch_pending": active && !started, "torrplay_starting": active && !started,
            "unconfirmed": false,
        }))
    }

    pub(super) async fn command(
        self: &Arc<Self>,
        command: Command,
        generation: u64,
    ) -> Result<Value> {
        match command {
            Command::Options => self.options(None),
            Command::Set { player } => {
                self.revision.fetch_add(1, Ordering::AcqRel);
                self.options(Some(player))
            }
            Command::Invalidate { sign_out } => {
                if let Some(mut stopped) = self.invalidate_playback(sign_out)
                    && sign_out
                {
                    tauri::async_runtime::spawn(async move {
                        tokio::time::timeout(
                            Duration::from_secs(10),
                            stopped.wait_for(|stopped| *stopped),
                        )
                        .await
                        .context("waiting for TorrPlayer to stop")?
                        .context("TorrPlayer stopped without confirming shutdown")?;
                        Ok::<(), anyhow::Error>(())
                    })
                    .await??;
                }
                self.options(None)
            }
            Command::Stop => {
                self.player.finish_delegated().await?;
                self.options(None)
            }
            Command::Reserve {
                grant,
                generation: expected,
            } => {
                ensure!(expected == generation, "the playback request changed");
                let _exchange = self
                    .exchanging
                    .try_lock()
                    .context("a grant exchange is pending")?;
                ensure!(
                    player_choice::configured_player().is_some(),
                    "TorrPlayer is unavailable"
                );
                ensure!(self.pending().is_none(), "a native launch is pending");
                let own = self.own.clone();
                let approval = approval_lease(&self.app, &own)
                    .map_err(|failure| anyhow::anyhow!(failure.message()))?;
                let exchange_approval = approval.clone();
                let exchanged = tauri::async_runtime::spawn(async move {
                    exchange_approval.check()?;
                    let request = api_client()?
                        .post(own.join(SESSION)?)
                        .json(&json!({ "grant": grant }));
                    tokio::select! {
                        biased;
                        () = exchange_approval.revoked() => anyhow::bail!("remote playback approval was revoked"),
                        reply = async { super::playback::json::<NativePlaybackSession>(request.send().await?).await } => reply,
                    }
                })
                .await;
                let session = exchanged??;
                let mut pending = self.pending();
                if generation != self.generation.load(Ordering::Acquire)
                    || approval.check().is_err()
                {
                    self.revoke(session, approval);
                    anyhow::bail!("the playback request changed");
                }
                if self.player.focus_delegated(&session) {
                    self.revoke(session, approval);
                    return Ok(json!({"focused": true}));
                }
                let id = self.revision.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
                *pending = Some(Reservation {
                    id,
                    deadline: Instant::now() + Duration::from_secs(30),
                    session: Some(session),
                    approval,
                });
                drop(pending);
                let weak = Arc::downgrade(self);
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    if let Some(bridge) = weak.upgrade() {
                        let mut pending = bridge.pending();
                        if pending
                            .as_ref()
                            .is_some_and(|reservation| reservation.id == id)
                            && let Some(Reservation {
                                session: Some(session),
                                approval,
                                ..
                            }) = pending.take_if(|reservation| reservation.session.is_some())
                        {
                            bridge.revoke(session, approval);
                        }
                    }
                });
                Ok(json!({"reservation": id}))
            }
            Command::Prepare { reservation } => {
                let (session, approval) = {
                    let mut pending = self.pending();
                    let pending = pending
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
                    (session, pending.approval.clone())
                };
                if let Err(error) = self.player.finish_delegated().await {
                    self.revoke(session, approval);
                    return Err(error);
                }
                let pending = self.pending();
                if generation != self.generation.load(Ordering::Acquire)
                    || approval.check().is_err()
                    || !pending.as_ref().is_some_and(|pending| {
                        pending.id == reservation && Instant::now() < pending.deadline
                    })
                {
                    self.revoke(session, approval);
                    anyhow::bail!("the playback request changed");
                }
                if let Err(error) = self.player.play_delegated(session.clone()) {
                    self.revoke(session, approval);
                    anyhow::bail!(error);
                }
                drop(pending);
                self.options(None)
            }
            Command::Status { reservation } => {
                ensure!(
                    self.pending()
                        .as_ref()
                        .is_some_and(|pending| pending.id == reservation),
                    "the playback reservation changed"
                );
                let (active, started) = self.player.delegated_state();
                if started || !active {
                    self.pending().take();
                }
                Ok(json!({"active": active, "started": started}))
            }
            Command::Skip { reservation } => {
                ensure!(
                    self.pending().as_ref().is_some_and(
                        |pending| pending.id == reservation && pending.session.is_none()
                    ),
                    "the playback reservation changed"
                );
                self.player.skip_delegated_preload();
                Ok(Value::Null)
            }
            Command::Cancel { reservation } => {
                ensure!(
                    self.pending()
                        .as_ref()
                        .is_some_and(|pending| pending.id == reservation),
                    "the playback reservation changed"
                );
                self.invalidate(true);
                Ok(Value::Null)
            }
        }
    }
}
