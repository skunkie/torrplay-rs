// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Top-frame-only bridge for the Linux remote WebKit view.

use anyhow::{Context, Result, ensure};
use gtk::prelude::*;
use std::sync::Arc;
use tauri::{AppHandle, Url};
use webkit2gtk::{
    UserContentInjectedFrames, UserContentManagerExt, UserScript, UserScriptInjectionTime, WebView,
    WebViewExt,
};

use super::ipc::{Bridge, Message, WEBKIT_SCRIPT, response_script};
use super::playback::Player;

const WORLD: &str = "torrplay-remote-player";
const HANDLER: &str = "torrplayRemotePlayer";
pub(super) fn install(
    view: &WebView,
    app: &AppHandle,
    own: Url,
    player: Arc<Player>,
) -> Result<Arc<Bridge>> {
    let manager = view
        .user_content_manager()
        .context("the remote WebView has no content manager")?;
    let bridge = Bridge::new(app, own.clone(), player);
    let navigation = bridge.clone();
    view.connect_uri_notify(move |_| navigation.invalidate(false));
    let weak_view = view.downgrade();
    let incoming = bridge.clone();
    let loading = bridge.clone();
    view.connect_load_changed(move |_, event| {
        if event == webkit2gtk::LoadEvent::Started {
            loading.invalidate(false);
        }
    });
    manager.connect_script_message_received(Some(HANDLER), move |_, message| {
        let bridge = &incoming;
        let Some(view) = weak_view.upgrade() else {
            return;
        };
        let Some(uri) = view.uri().and_then(|value| Url::parse(&value).ok()) else {
            return;
        };
        if uri.origin() != own.origin() || !uri.username().is_empty() || uri.password().is_some() {
            return;
        }
        let Some(raw) = message.js_value().map(|value| value.to_string()) else {
            return;
        };
        if raw.len() > 4096 {
            return;
        }
        let Ok(message) = serde_json::from_str::<Message>(&raw) else {
            return;
        };
        let bridge = bridge.clone();
        let view = view.downgrade();
        let Some((permit, document, generation)) = bridge.admit(&message.command) else {
            return;
        };
        gtk::glib::spawn_future_local(async move {
            let _permit = permit;
            // Playback deadlines require a Tokio reactor. Only the reply touches GTK.
            let handler = bridge.clone();
            let result = tauri::async_runtime::spawn(async move {
                handler.command(message.command, generation).await
            })
            .await
            .map_err(anyhow::Error::from)
            .and_then(|reply| reply);
            if let Some(view) = view.upgrade()
                && bridge.current_document(document)
                && view.uri().as_deref() == Some(uri.as_str())
                && let Ok(script) = response_script(&message.id, result)
            {
                view.evaluate_javascript(
                    &script,
                    Some(WORLD),
                    None,
                    gtk::gio::Cancellable::NONE,
                    |_| {},
                );
            }
        });
    });
    // The native handler exists only in this isolated world, and only the
    // top frame receives the adapter that can submit to it.
    ensure!(
        manager.register_script_message_handler_in_world(HANDLER, WORLD),
        "the remote playback IPC handler is unavailable"
    );
    manager.add_script(&UserScript::for_world(
        WEBKIT_SCRIPT,
        UserContentInjectedFrames::TopFrame,
        UserScriptInjectionTime::Start,
        WORLD,
        &[],
        &[],
    ));
    Ok(bridge)
}
