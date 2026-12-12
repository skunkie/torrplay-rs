// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Remote configuration and connection policy. The platform windows attach a
//! separate browser without Tauri IPC.

use std::error::Error;
use std::fs::File;
use std::io::Read;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Url};
use tauri_plugin_dialog::{DialogExt as TauriDialogExt, MessageDialogKind};

#[cfg(any(windows, target_os = "macos"))]
mod desktop_window;
#[cfg(target_os = "linux")]
mod dialog;
#[cfg(any(feature = "service-player", target_os = "macos"))]
mod ipc;
#[cfg(all(target_os = "linux", feature = "service-player"))]
mod ipc_linux;
#[cfg(target_os = "linux")]
mod window;
#[cfg(any(windows, target_os = "macos"))]
use desktop_window as window;
#[cfg(any(windows, target_os = "macos"))]
use desktop_window as dialog;
#[cfg(any(feature = "service-player", target_os = "macos"))]
pub(crate) mod media;
#[cfg(any(feature = "service-player", target_os = "macos"))]
pub(crate) mod playback;

#[cfg(target_os = "linux")]
pub use dialog::add_connection_menu;

pub const LABEL: &str = "remote";
const ENDPOINT: &str = "/api/v1";
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SETTINGS: u64 = 256 * 1024;
const MAX_ENTRY_POINT: usize = 32 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    url: Url,
    allow_http: bool,
}

#[cfg(target_os = "macos")]
impl Target {
    pub(crate) fn arguments(&self) -> Vec<String> {
        let mut args = vec![format!("--server={}", origin(&self.url))];
        if self.allow_http {
            args.push("--allow-lan-http".into());
        }
        args
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub enum Failure {
    Address,
    Arguments,
    Approval,
    Certificate,
    Timeout,
    Connection,
    Response,
    Page,
    Settings,
    Duplicate,
    Window,
    OtherServer,
}

impl Failure {
    pub fn message(self) -> &'static str {
        match self {
            Self::Address => language(
                "Enter an HTTPS origin or a private IP address with HTTP, without a path.",
                "Укажите адрес HTTPS или частный IP-адрес с HTTP. Путь указывать не нужно.",
            ),
            Self::Arguments => language(
                "Add torrent files and magnet links in the remote server's web interface.",
                "Добавляйте торрент-файлы и magnet-ссылки в веб-интерфейсе удалённого сервера.",
            ),
            Self::Approval => language(
                "Allow the unencrypted connection to use this address.",
                "Разрешите соединение без шифрования для этого адреса.",
            ),
            Self::Certificate => language(
                "The server's certificate could not be verified.",
                "Не удалось проверить сертификат сервера.",
            ),
            Self::Timeout => language(
                "The server took too long to respond.",
                "Сервер не ответил вовремя.",
            ),
            Self::Connection => language(
                "Could not connect to TorrPlay.",
                "Не удалось подключиться к TorrPlay.",
            ),
            Self::Response => language(
                "The server did not return the TorrPlay API.",
                "Сервер не вернул ответ API TorrPlay.",
            ),
            Self::Page => language(
                "Could not load the server page.",
                "Не удалось открыть страницу сервера.",
            ),
            Self::Settings => language(
                "Could not read or save remote server settings.",
                "Не удалось прочитать или сохранить настройки удалённых серверов.",
            ),
            Self::Duplicate => {
                language("This server is already saved.", "Этот сервер уже сохранён.")
            }
            Self::Window => language(
                "Could not open the remote window.",
                "Не удалось открыть окно удалённого сервера.",
            ),
            Self::OtherServer => language(
                "Close the remote window before connecting to another server.",
                "Закройте окно удалённого сервера, чтобы подключиться к другому.",
            ),
        }
    }
}

pub(crate) fn language(english: &'static str, russian: &'static str) -> &'static str {
    if sys_locale::get_locale().is_some_and(|locale| locale.starts_with("ru")) {
        russian
    } else {
        english
    }
}

pub fn connect_label() -> &'static str {
    language("Connect to Server…", "Подключиться к серверу…")
}

fn address(input: &str) -> Result<Url, Failure> {
    let (scheme, rest) = input.split_once("://").ok_or(Failure::Address)?;
    if rest.contains(['?', '#', '\\']) || input.chars().any(char::is_whitespace) {
        return Err(Failure::Address);
    }
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty() || authority.contains(['/', '@']) {
        return Err(Failure::Address);
    }
    let url = Url::parse(input).map_err(|_| Failure::Address)?;
    if url.host().is_none() {
        return Err(Failure::Address);
    }
    if scheme.eq_ignore_ascii_case("https") {
        return Ok(url);
    }
    if !scheme.eq_ignore_ascii_case("http") {
        return Err(Failure::Address);
    }
    let private = if let Some(rest) = authority.strip_prefix('[') {
        rest.split_once(']').is_some_and(|(literal, _)| {
            literal
                .parse::<Ipv6Addr>()
                .is_ok_and(|address| address.is_unique_local())
        })
    } else {
        authority
            .split(':')
            .next()
            .and_then(|literal| literal.parse::<Ipv4Addr>().ok())
            .is_some_and(|address| address.is_private())
    };
    private.then_some(url).ok_or(Failure::Address)
}

fn origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

pub fn parse(options: &[String], has_association: bool) -> Option<Result<Target, Failure>> {
    if !options.iter().any(|option| {
        option == "--server" || option.starts_with("--server=") || option == "--allow-lan-http"
    }) {
        return None;
    }
    let mut url = None;
    let mut allow_http = false;
    let mut options = options.iter().map(String::as_str);
    while let Some(option) = options.next() {
        match option {
            "--allow-lan-http" if !allow_http => allow_http = true,
            "--server" if url.is_none() => url = options.next(),
            _ if url.is_none() && option.starts_with("--server=") => {
                url = option.strip_prefix("--server=");
            }
            _ => return Some(Err(Failure::Address)),
        }
    }
    Some((|| {
        let url = address(url.ok_or(Failure::Address)?)?;
        if allow_http && url.scheme() != "http" {
            return Err(Failure::Address);
        }
        if has_association {
            return Err(Failure::Arguments);
        }
        Ok(Target { url, allow_http })
    })())
}

#[derive(Default)]
pub struct WindowTarget(Mutex<Option<OpenTarget>>);

struct OpenTarget {
    url: Url,
    closing: bool,
    reopen: bool,
    approval: ApprovalLease,
}

/// An active window's approval. Revocation stays in effect for work that
/// started in this window, even if the user approves a replacement window.
#[derive(Clone)]
pub(crate) struct ApprovalLease(Arc<tokio::sync::watch::Sender<bool>>);

impl Default for ApprovalLease {
    fn default() -> Self {
        Self(Arc::new(tokio::sync::watch::channel(false).0))
    }
}

impl ApprovalLease {
    fn is_revoked(&self) -> bool {
        *self.0.borrow()
    }

    fn revoke(&self) {
        self.0.send_replace(true);
    }

    #[cfg(any(feature = "service-player", target_os = "macos"))]
    pub(crate) fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.is_revoked(), Failure::Approval.message());
        Ok(())
    }

    #[cfg(any(feature = "service-player", target_os = "macos"))]
    pub(crate) async fn revoked(&self) {
        let _ = self.0.subscribe().wait_for(|revoked| *revoked).await;
    }
}

impl WindowTarget {
    fn opened(&self, url: Url) -> anyhow::Result<()> {
        *self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("remote window state"))? = Some(OpenTarget {
            url,
            closing: false,
            reopen: false,
            approval: ApprovalLease::default(),
        });
        Ok(())
    }

    fn revoke_approval(&self, url: &Url) -> bool {
        let Ok(mut current) = self.0.lock() else {
            return false;
        };
        let Some(active) = current
            .as_mut()
            .filter(|active| url.scheme() == "http" && active.url.origin() == url.origin())
        else {
            return false;
        };
        active.approval.revoke();
        active.closing = true;
        active.reopen = true;
        true
    }

    fn approval_revoked(&self) -> bool {
        self.0.lock().is_ok_and(|target| {
            target
                .as_ref()
                .is_some_and(|active| active.approval.is_revoked())
        })
    }

    fn closing(&self) {
        if let Ok(mut target) = self.0.lock()
            && let Some(target) = target.as_mut()
        {
            target.closing = true;
        }
    }

    #[cfg(target_os = "linux")]
    fn is_closing(&self) -> bool {
        self.0
            .lock()
            .is_ok_and(|target| target.as_ref().is_some_and(|target| target.closing))
    }

    fn closed(&self, app: &AppHandle) {
        let previous = self.0.lock().ok().and_then(|mut target| target.take());
        if let Some(target) = previous.filter(|target| target.reopen) {
            #[cfg(all(feature = "engine", target_os = "macos"))]
            if crate::application::defer_remote_launch(
                app,
                Ok(Target {
                    url: target.url.clone(),
                    allow_http: false,
                }),
            )
            .is_none()
            {
                return;
            }
            // Keep a window for errors if the last window just closed.
            // The new window rechecks approval before sending any request.
            if window::open_window(app, target.url).is_err() {
                failure_dialog(app, Failure::Window);
            }
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SavedServer {
    origin: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    name: String,
}

impl SavedServer {
    fn label(&self) -> String {
        if self.name.is_empty() {
            self.origin.clone()
        } else {
            format!("{} ({})", self.name, self.origin)
        }
    }
}

const SERVER_PREFERENCES_FORMAT: u32 = 1;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Preferences {
    format_version: u32,
    saved_servers: Vec<SavedServer>,
    lan_http_approvals: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_connected: Option<String>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            format_version: SERVER_PREFERENCES_FORMAT,
            saved_servers: Vec::new(),
            lan_http_approvals: Vec::new(),
            last_connected: None,
        }
    }
}

fn settings_path(app: &AppHandle) -> anyhow::Result<PathBuf> {
    Ok(app.path().app_config_dir()?.join("remote-servers.json"))
}

impl Preferences {
    fn load(path: &Path) -> anyhow::Result<Self> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_SETTINGS + 1).read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() as u64 <= MAX_SETTINGS);
        let settings: Self = serde_json::from_slice(&bytes)?;
        anyhow::ensure!(
            settings.format_version == SERVER_PREFERENCES_FORMAT,
            "unsupported remote server settings format"
        );
        let canonical = |value: &str| address(value).ok().filter(|url| origin(url) == value);
        anyhow::ensure!(
            settings
                .saved_servers
                .iter()
                .all(|entry| canonical(&entry.origin).is_some())
                && settings
                    .lan_http_approvals
                    .iter()
                    .all(|value| { canonical(value).is_some_and(|url| url.scheme() == "http") })
                && settings
                    .last_connected
                    .as_deref()
                    .is_none_or(|value| canonical(value).is_some()),
            "invalid entry in remote server settings"
        );
        Ok(settings)
    }

    fn write(&self, path: &Path) -> anyhow::Result<()> {
        let directory = path.parent().context("locating remote server settings")?;
        let bytes = serde_json::to_vec(self)?;
        anyhow::ensure!(bytes.len() as u64 <= MAX_SETTINGS);
        std::fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        std::io::Write::write_all(&mut file, &bytes)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    }

    fn approved(&self, url: &Url) -> bool {
        self.lan_http_approvals.contains(&origin(url))
    }

    fn saved_server(&self, origin: &str) -> Option<&SavedServer> {
        self.saved_servers
            .iter()
            .find(|entry| entry.origin == origin)
    }

    fn server_choices(&self) -> impl Iterator<Item = (&str, String)> {
        let last = self.last_connected.as_deref();
        last.into_iter()
            .map(move |origin| {
                let label = self.saved_server(origin).map_or_else(
                    || {
                        format!(
                            "{} ({origin})",
                            language("Last connected", "Последнее подключение")
                        )
                    },
                    SavedServer::label,
                );
                (origin, label)
            })
            .chain(
                self.saved_servers
                    .iter()
                    .filter(move |entry| Some(entry.origin.as_str()) != last)
                    .map(|entry| (entry.origin.as_str(), entry.label())),
            )
    }
}

fn remember_connected(app: &AppHandle, url: &Url) {
    let result = (|| -> anyhow::Result<()> {
        let path = settings_path(app)?;
        let mut preferences = Preferences::load(&path)?;
        let connected = origin(url);
        if preferences.last_connected.as_deref() != Some(&connected) {
            preferences.last_connected = Some(connected);
            preferences.write(&path)?;
            dialog::refresh_server_choices(&preferences);
        }
        Ok(())
    })();
    if result.is_err() {
        tracing::warn!("could not remember the last connected server");
    }
}

fn require_approval(app: &AppHandle, url: &Url) -> Result<(), Failure> {
    if url.scheme() == "http" {
        let path = settings_path(app).map_err(|_| Failure::Settings)?;
        let preferences = Preferences::load(&path).map_err(|_| Failure::Settings)?;
        if !preferences.approved(url) {
            return Err(Failure::Approval);
        }
    }
    Ok(())
}

#[cfg(any(feature = "service-player", target_os = "macos"))]
pub(crate) fn approval_lease(app: &AppHandle, own: &Url) -> Result<ApprovalLease, Failure> {
    let lease = app
        .state::<WindowTarget>()
        .0
        .lock()
        .map_err(|_| Failure::Window)?
        .as_ref()
        .filter(|active| active.url.origin() == own.origin())
        .map(|active| active.approval.clone())
        .ok_or(Failure::Window)?;
    require_approval(app, own)?;
    if lease.is_revoked() {
        return Err(Failure::Approval);
    }
    Ok(lease)
}

#[cfg(target_os = "linux")]
fn approval_removed(app: &AppHandle, url: &Url) {
    if app.state::<WindowTarget>().revoke_approval(url) {
        window::approval_removed(app);
    }
}

fn approval_notice() -> &'static str {
    language(
        "Forgetting approval disconnects TorrPlay from this server and stops its TorrPlayer playback.",
        "Если отозвать разрешение, TorrPlay отключится от этого сервера и остановит воспроизведение в TorrPlayer.",
    )
}

fn transport_error(error: reqwest::Error) -> Failure {
    if error.is_timeout() {
        return Failure::Timeout;
    }
    let mut current: Option<&dyn Error> = Some(&error);
    while let Some(cause) = current {
        if matches!(
            cause.downcast_ref::<rustls::Error>(),
            Some(rustls::Error::InvalidCertificate(_) | rustls::Error::NoCertificatesPresented)
        ) {
            return Failure::Certificate;
        }
        current = cause
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
            .map(|source| source as &dyn Error)
            .or_else(|| cause.source());
    }
    Failure::Connection
}

async fn probe(own: Url) -> Result<(), Failure> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(TIMEOUT)
        .build()
        .map_err(transport_error)?;
    let endpoint = own.join(ENDPOINT).map_err(|_| Failure::Address)?;
    let mut response = client.get(endpoint).send().await.map_err(transport_error)?;
    let json = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"));
    if response.status() != reqwest::StatusCode::OK || !json {
        return Err(Failure::Response);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        if chunk.len() > MAX_ENTRY_POINT - bytes.len() {
            return Err(Failure::Response);
        }
        bytes.extend_from_slice(&chunk);
    }
    let entry: torrplay_api::EntryPoint =
        serde_json::from_slice(&bytes).map_err(|_| Failure::Response)?;
    (entry.links.self_field == ENDPOINT)
        .then_some(())
        .ok_or(Failure::Response)
}

fn failure_dialog(app: &AppHandle, failure: Failure) {
    tracing::warn!(?failure, "remote server request was rejected");
    let handle = app.clone();
    app.dialog()
        .message(failure.message())
        .title(connect_label())
        .kind(MessageDialogKind::Error)
        .buttons(tauri_plugin_dialog::MessageDialogButtons::OkCancelCustom(
            connect_label().into(),
            language("Close", "Закрыть").into(),
        ))
        .show(move |edit| {
            if edit {
                show_connect(&handle);
            } else {
                #[cfg(feature = "client")]
                crate::client::exit_after_failed_startup(&handle);
                #[cfg(all(feature = "engine", target_os = "macos"))]
                crate::application::exit_after_remote_failure(&handle);
            }
        });
}

pub fn launch(app: &AppHandle, requested: Result<Target, Failure>) {
    let handle = app.clone();
    if app
        .run_on_main_thread(move || launch_on_main_thread(&handle, requested))
        .is_err()
    {
        tracing::warn!("could not dispatch remote connection");
    }
}

pub(crate) fn launch_on_main_thread(app: &AppHandle, requested: Result<Target, Failure>) {
    #[cfg(all(feature = "engine", target_os = "macos"))]
    let Some(requested) = crate::application::defer_remote_launch(app, requested) else {
        return;
    };
    if let Err(failure) = requested.and_then(|target| connect(app, target)) {
        failure_dialog(app, failure);
    }
}

fn connect(app: &AppHandle, target: Target) -> Result<(), Failure> {
    let path = settings_path(app).map_err(|_| Failure::Settings)?;
    let mut preferences = Preferences::load(&path).map_err(|_| Failure::Settings)?;
    if target.url.scheme() == "http" && !preferences.approved(&target.url) {
        if !target.allow_http {
            return Err(Failure::Approval);
        }
        preferences.lan_http_approvals.push(origin(&target.url));
        preferences.write(&path).map_err(|_| Failure::Settings)?;
    }
    let state = app.state::<WindowTarget>();
    if let Some(window) = app.get_window(LABEL) {
        {
            let mut active = state.0.lock().map_err(|_| Failure::Window)?;
            let active = active
                .as_mut()
                .filter(|active| active.url == target.url)
                .ok_or(Failure::OtherServer)?;
            if active.closing {
                active.reopen = true;
                return Ok(());
            }
        }
        #[cfg(target_os = "macos")]
        let focus_owner = !focus_macos_owned_form(app, window.label());
        #[cfg(not(target_os = "macos"))]
        let focus_owner = true;
        if focus_owner {
            let _ = window.unminimize();
            let _ = window.show();
            let _ = window.set_focus();
        }
        #[cfg(any(windows, target_os = "macos"))]
        desktop_window::retry_after_approval();
        #[cfg(target_os = "linux")]
        window::retry_after_approval();
        return Ok(());
    }
    window::open_window(app, target.url).map_err(|_| Failure::Window)
}

#[cfg(target_os = "macos")]
pub(crate) fn focus_macos_owned_form(app: &AppHandle, owner: &str) -> bool {
    desktop_window::focus_owned_form(app, owner)
}

#[cfg(target_os = "linux")]
fn button(english: &'static str, russian: &'static str) -> gtk::Button {
    gtk::Button::with_label(language(english, russian))
}

pub fn show_connect(app: &AppHandle) {
    let handle = app.clone();
    if app
        .run_on_main_thread(move || {
            if dialog::connect_dialog(&handle).is_err() {
                failure_dialog(&handle, Failure::Settings);
            }
        })
        .is_err()
    {
        tracing::warn!("could not open the server dialog");
    }
}

#[cfg(all(feature = "remote-ipc-smoke", any(windows, target_os = "macos")))]
pub(crate) fn storage_smoke_script(own: &Url, view: &str) -> String {
    let Ok(run) = std::env::var("TORRPLAY_SMOKE_STORAGE_RUN") else {
        return String::new();
    };
    if run.len() != 32 || !run.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return String::new();
    }
    let origin = serde_json::json!(origin(own));
    format!(
        r#"if (window.top === window && location.origin === {origin}) {{
            addEventListener("DOMContentLoaded", () => {{
                const key = "torrplay-smoke-{run}";
                const cookie = () => document.cookie.split("; ")
                    .find(entry => entry.startsWith(key + "="))?.slice(key.length + 1);
                const savedStorage = localStorage.getItem(key) || "empty";
                const savedCookie = cookie() || "empty";
                localStorage.setItem(key, "{view}");
                document.cookie = key + "={view}; Max-Age=3600; Path=/; SameSite=Lax";
                if (localStorage.getItem(key) !== "{view}" || cookie() !== "{view}") return;
                const observation = document.createElement("p");
                observation.textContent = "TorrPlay storage " + location.origin
                    + " {view} " + savedStorage + " " + savedCookie;
                observation.style.cssText = "position:fixed;top:0;left:0;z-index:2147483647";
                document.body.appendChild(observation);
            }}, {{once: true}});
        }}"#
    )
}

#[cfg(windows)]
pub(crate) use desktop_window::install_local_title_bar;
#[cfg(any(windows, target_os = "macos"))]
pub(crate) use desktop_window::menu_action;
#[cfg(target_os = "macos")]
pub(crate) use desktop_window::{
    begin_quit, finish_on_quit, install_app_menu, macos_connection_menu,
};

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn remote_server_settings_require_the_current_format() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("remote-servers.json");
        for unsupported in [
            r#"{"saved_servers":[],"lan_http_approvals":[]}"#,
            r#"{"format_version":0,"saved_servers":[],"lan_http_approvals":[]}"#,
        ] {
            fs::write(&path, unsupported)?;
            assert!(Preferences::load(&path).is_err());
            assert_eq!(fs::read_to_string(&path)?, unsupported);
        }
        Preferences::default().write(&path)?;
        assert_eq!(
            Preferences::load(&path)?.format_version,
            SERVER_PREFERENCES_FORMAT
        );
        Ok(())
    }

    #[test]
    fn the_last_connected_server_is_first_without_duplicating_a_bookmark() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("remote-servers.json");
        let known = "https://saved.example";
        let recent = "http://192.168.1.20:8642";
        let mut preferences = Preferences::default();
        preferences.saved_servers.push(SavedServer {
            origin: known.into(),
            name: "Saved".into(),
        });
        preferences.last_connected = Some(recent.into());
        preferences.write(&path)?;

        let mut preferences = Preferences::load(&path)?;
        assert_eq!(
            preferences
                .server_choices()
                .map(|(origin, _)| origin)
                .collect::<Vec<_>>(),
            [recent, known]
        );
        assert!(preferences.saved_server(recent).is_none());
        assert!(!preferences.approved(&Url::parse(recent)?));

        preferences.saved_servers.push(SavedServer {
            origin: recent.into(),
            name: "Living room".into(),
        });
        assert_eq!(
            preferences.server_choices().collect::<Vec<_>>(),
            [
                (recent, format!("Living room ({recent})")),
                (known, format!("Saved ({known})"))
            ]
        );
        Ok(())
    }

    #[test]
    fn origins_use_https_or_literal_private_addresses() {
        for (input, expected) in [
            ("HTTPS://Example.COM:443/", "https://example.com"),
            ("https://[::1]:9443", "https://[::1]:9443"),
            ("http://192.168.1.20:8642", "http://192.168.1.20:8642"),
            ("http://[fd01::1]", "http://[fd01::1]"),
        ] {
            assert_eq!(
                address(input).map(|url| origin(&url)),
                Ok(expected.to_owned())
            );
        }
        for input in [
            "https://secret@example.com",
            "https://@example.com",
            "https://example.com/?",
            "https://example.com/#",
            "https://example.com/path",
            "https://example.com/./",
            "https://example.com\\",
            "http://localhost",
            "http://127.0.0.1",
            "http://192.168.276",
            "http://0xc0a80101",
            "http://[::ffff:c0a8:101]",
            "http://100.64.0.1",
            "http://169.254.1.1",
            "http://[fe80::1]",
            "http://172.15.255.255",
            "http://172.32.0.0",
            "http://[fe00::1]",
        ] {
            assert_eq!(address(input), Err(Failure::Address));
        }
    }

    #[test]
    fn approval_and_server_bookmark_persist_independently() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("remote-servers.json");
        let mut settings = Preferences::load(&path)?;
        let url = address("http://10.1.2.3:8642").expect("private fixture");
        settings.lan_http_approvals.push(origin(&url));
        settings.write(&path)?;
        let mut settings = Preferences::load(&path)?;
        assert!(settings.saved_servers.is_empty());
        assert!(settings.approved(&url));
        settings.saved_servers.push(SavedServer {
            origin: origin(&url),
            name: "Fixture".into(),
        });
        settings.lan_http_approvals.clear();
        settings.write(&path)?;
        let settings = Preferences::load(&path)?;
        assert_eq!(settings.saved_servers[0].name, "Fixture");
        assert!(!settings.approved(&url));
        Ok(())
    }

    #[test]
    fn forgetting_approval_only_retires_the_matching_window_and_its_lease() -> anyhow::Result<()> {
        let server = address("http://10.1.2.3:8642").expect("private fixture");
        let other_port = address("http://10.1.2.3:8643").expect("private fixture");
        let target = WindowTarget::default();
        target.opened(server.clone())?;
        let lease = target.0.lock().unwrap().as_ref().unwrap().approval.clone();

        assert!(!target.revoke_approval(&other_port));
        assert!(!lease.is_revoked());
        assert!(target.revoke_approval(&server));
        assert!(lease.is_revoked());
        {
            let window = target.0.lock().unwrap();
            let active = window.as_ref().unwrap();
            assert!(active.closing && active.reopen);
        }

        target.opened(server)?;
        assert!(!target.approval_revoked());
        assert!(lease.is_revoked());
        Ok(())
    }

    #[test]
    fn remote_launches_reject_mixed_associations_and_misplaced_http_approval() {
        let options = |values: &[&str]| {
            values
                .iter()
                .map(|value| (*value).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            parse(&options(&["--allow-lan-http"]), false),
            Some(Err(Failure::Address))
        );
        assert_eq!(
            parse(
                &options(&["--server=https://torrplay.example", "--allow-lan-http"]),
                false
            ),
            Some(Err(Failure::Address))
        );
        assert_eq!(
            parse(&options(&["--server", "https://torrplay.example"]), true),
            Some(Err(Failure::Arguments))
        );
        let remote = options(&["--server=http://172.16.0.1:8642", "--allow-lan-http"]);
        assert!(matches!(
            parse(&remote, false),
            Some(Ok(Target {
                allow_http: true,
                ..
            }))
        ));
    }

    #[tokio::test]
    async fn the_probe_rejects_redirects_and_bounds_entry_point_bodies() -> anyhow::Result<()> {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        for (status, body) in [
            ("302 Found\r\nLocation: /other", Vec::new()),
            ("200 OK", vec![b' '; MAX_ENTRY_POINT + 1]),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let url = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
            let server = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                let (mut stream, _) = listener.accept()?;
                stream.set_read_timeout(Some(Duration::from_secs(2)))?;
                let mut request = String::new();
                let mut reader = BufReader::new(&stream).take(4096);
                reader.read_line(&mut request)?;
                assert_eq!(request, "GET /api/v1 HTTP/1.1\r\n");
                loop {
                    request.clear();
                    if reader.read_line(&mut request)? == 0 || request == "\r\n" {
                        break;
                    }
                    assert!(!request.to_ascii_lowercase().starts_with("authorization:"));
                }
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )?;
                stream.write_all(&body)?;
                Ok(())
            });
            assert_eq!(probe(url).await, Err(Failure::Response));
            server.await??;
        }
        Ok(())
    }
}
