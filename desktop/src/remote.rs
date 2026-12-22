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
use tauri_plugin_dialog::{DialogExt as TauriDialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_opener::OpenerExt;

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

#[cfg(any(target_os = "macos", target_os = "linux", feature = "service-player"))]
pub(crate) fn launch_bytes(target: &Result<Target, Failure>) -> usize {
    target
        .as_ref()
        .map_or(0, |target| target.url.as_str().len() + 32)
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
    SettingsVersion,
    Dialog,
    RevocationUnconfirmed,
    Duplicate,
    Window,
    OtherServer,
}

impl Failure {
    fn settings(error: anyhow::Error) -> Self {
        if error.is::<crate::preferences::UnsupportedVersion>() {
            Self::SettingsVersion
        } else {
            Self::Settings
        }
    }

    fn dialog_controls(
        self,
        actions: MessageDialogButtons,
    ) -> (MessageDialogKind, MessageDialogButtons) {
        // Retrying or editing the address would read the same incompatible file.
        if self == Self::SettingsVersion {
            (MessageDialogKind::Warning, MessageDialogButtons::Ok)
        } else {
            (MessageDialogKind::Error, actions)
        }
    }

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
            Self::RevocationUnconfirmed => language(
                "HTTP approval revoked. After a system crash, check whether the approval returned.",
                "Разрешение на HTTP отозвано. После сбоя системы проверьте, не появилось ли оно снова.",
            ),
            Self::SettingsVersion => language(
                "TorrPlay requires format version 1 for remote-servers.json. Quit TorrPlay and rename or delete the file to reset your server settings.",
                "Для remote-servers.json нужна версия формата 1. Чтобы сбросить настройки серверов, закройте TorrPlay и переименуйте или удалите файл.",
            ),
            Self::Settings => language(
                "Could not read or save remote server settings.",
                "Не удалось прочитать или сохранить настройки удалённых серверов.",
            ),
            Self::Duplicate => {
                language("This server is already saved.", "Этот сервер уже сохранён.")
            }
            Self::Dialog => language(
                "Could not open the connection dialog.",
                "Не удалось открыть окно подключения.",
            ),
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
    if crate::window::locale().is_some_and(|locale| locale.starts_with("ru")) {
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
    label: String,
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

fn window_title(url: &Url, label: &str) -> String {
    if url.scheme() == "http" {
        let warning = language("Unencrypted connection", "Соединение без шифрования");
        // The native Windows caption clips the right end at narrow widths.
        let prefix = if cfg!(windows) { "⚠ " } else { "" };
        format!("{prefix}{label} ({warning})")
    } else {
        label.to_owned()
    }
}

impl WindowTarget {
    fn title(&self, preferences: Option<&Preferences>) -> Option<String> {
        let mut active = self.0.lock().ok()?;
        let target = active.as_mut()?;
        if let Some(preferences) = preferences {
            target.label = preferences.server_label(&target.url);
        }
        Some(window_title(&target.url, &target.label))
    }

    fn opened(&self, url: Url, preferences: &Preferences) -> anyhow::Result<()> {
        *self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("remote window state"))? = Some(OpenTarget {
            label: preferences.server_label(&url),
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
            let preferences = settings_path(app)
                .and_then(|path| Preferences::load(&path))
                .unwrap_or_default();
            if window::open_window(app, target.url, &preferences).is_err() {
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

#[derive(Debug)]
struct DirectorySyncFailed;

impl std::fmt::Display for DirectorySyncFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("remote settings replaced but directory sync failed")
    }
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
        crate::preferences::check_version(
            &bytes,
            "remote-servers.json",
            SERVER_PREFERENCES_FORMAT,
        )?;
        let settings: Self = serde_json::from_slice(&bytes)?;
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
        self.publish(
            path,
            #[cfg(unix)]
            std::fs::File::sync_all,
        )
    }

    fn publish(
        &self,
        path: &Path,
        #[cfg(unix)] sync: impl FnOnce(&std::fs::File) -> std::io::Result<()>,
    ) -> anyhow::Result<()> {
        let directory = path.parent().context("locating remote server settings")?;
        let bytes = serde_json::to_vec(self)?;
        anyhow::ensure!(bytes.len() as u64 <= MAX_SETTINGS);
        std::fs::create_dir_all(directory)?;
        #[cfg(unix)]
        let parent = std::fs::File::open(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        std::io::Write::write_all(&mut file, &bytes)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        #[cfg(unix)]
        sync(&parent).context(DirectorySyncFailed)?;
        Ok(())
    }

    // Once published, close live admission even if persistence across a crash is uncertain.
    fn forget_approval(
        &mut self,
        url: &Url,
        save: impl FnOnce(&Self) -> anyhow::Result<()>,
    ) -> anyhow::Result<Option<Failure>> {
        let canonical = origin(url);
        self.lan_http_approvals.retain(|entry| entry != &canonical);
        match save(self) {
            Ok(()) => Ok(None),
            Err(error) if error.is::<DirectorySyncFailed>() => {
                Ok(Some(Failure::RevocationUnconfirmed))
            }
            Err(error) => Err(error),
        }
    }

    fn approved(&self, url: &Url) -> bool {
        self.lan_http_approvals.contains(&origin(url))
    }

    // A failed address can be a draft with no corresponding picker entry.
    fn initial_server<'a>(&'a self, failed: Option<&'a str>) -> (&'a str, Option<&'a str>) {
        let recent = self.last_connected.as_deref();
        let input = failed.or(recent).unwrap_or_default();
        let selected =
            (recent == Some(input) || self.saved_server(input).is_some()).then_some(input);
        (input, selected)
    }

    fn server_label(&self, url: &Url) -> String {
        let address = origin(url);
        self.saved_server(&address)
            .map(|server| server.name.trim())
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or(address)
    }

    fn window_title(&self, url: &Url) -> String {
        window_title(url, &self.server_label(url))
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
            dialog::refresh_preferences(&preferences);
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
        let preferences = Preferences::load(&path).map_err(Failure::settings)?;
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

fn approval_status() -> &'static str {
    language(
        "Unencrypted connections are allowed for this address.",
        "Для этого адреса разрешены соединения без шифрования.",
    )
}

fn approval_notice() -> &'static str {
    language(
        "Forgetting approval disconnects TorrPlay from this server and stops its TorrPlayer playback.",
        "Если отозвать разрешение, TorrPlay отключится от этого сервера и остановит воспроизведение в TorrPlayer.",
    )
}

const PLAYBACK_DISCLOSURE: &str = "If TorrPlayer is available, pages from the connected server can launch it without a click when the server authorizes playback.";
const LAN_HTTP_DISCLOSURE: &str = "Others on the network can read or modify unencrypted traffic. Anyone who modifies it can act as the server.";

fn playback_disclosure() -> &'static str {
    language(
        PLAYBACK_DISCLOSURE,
        "Если TorrPlayer доступен, страницы подключённого сервера могут запускать его без нажатия кнопки. Для запуска нужно разрешение сервера.",
    )
}

fn lan_http_disclosure() -> &'static str {
    language(
        LAN_HTTP_DISCLOSURE,
        "Другие участники сети могут читать и изменять данные без шифрования. Тот, кто изменит данные, сможет действовать от имени сервера.",
    )
}

pub(crate) fn print_cli_disclosure() {
    println!("\n{PLAYBACK_DISCLOSURE}\n{LAN_HTTP_DISCLOSURE}");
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

fn open_browser(app: &AppHandle, url: &Url) {
    if require_approval(app, url).is_err() {
        show_connect(app);
        return;
    }
    if app.opener().open_url(url.as_str(), None::<&str>).is_err() {
        app.dialog()
            .message(language(
                "Could not open the browser.",
                "Не удалось открыть браузер.",
            ))
            .kind(MessageDialogKind::Error)
            .show(|_| {});
    }
}

fn failure_dialog(app: &AppHandle, failure: Failure) {
    tracing::warn!(?failure, "remote server request was rejected");
    let handle = app.clone();
    let (kind, buttons) = failure.dialog_controls(MessageDialogButtons::OkCancelCustom(
        connect_label().into(),
        language("Close", "Закрыть").into(),
    ));
    app.dialog()
        .message(failure.message())
        .title(connect_label())
        .kind(kind)
        .buttons(buttons)
        .show(move |edit| {
            if edit && failure != Failure::SettingsVersion {
                show_connect(&handle);
            } else {
                // A submitted picker may have been opened from a remote
                // approval prompt, then rejected (e.g. a different origin).
                #[cfg(any(windows, target_os = "macos"))]
                let _ = handle.run_on_main_thread(desktop_window::restore_approval_prompt);
                #[cfg(feature = "client")]
                crate::client::exit_if_idle(&handle, 1);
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
    let mut preferences = Preferences::load(&path).map_err(Failure::settings)?;
    if target.url.scheme() == "http" && !preferences.approved(&target.url) {
        if !target.allow_http {
            return Err(Failure::Approval);
        }
        preferences.lan_http_approvals.push(origin(&target.url));
        preferences.write(&path).map_err(|_| Failure::Settings)?;
        dialog::refresh_preferences(&preferences);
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
    window::open_window(app, target.url, &preferences).map_err(|_| Failure::Window)
}

#[cfg(target_os = "macos")]
pub(crate) fn focus_macos_owned_form(app: &AppHandle, owner: &str) -> bool {
    desktop_window::focus_owned_form(app, owner)
}

#[cfg(target_os = "linux")]
fn button(english: &'static str, russian: &'static str) -> gtk::Button {
    gtk::Button::with_label(language(english, russian))
}

fn close_and_edit_label() -> &'static str {
    language("Close and edit address", "Закрыть и изменить адрес")
}

fn edit_failed_address(window: &tauri::Window, own: &Url) -> Result<(), Failure> {
    // Open the independent picker before closing the last remote window.
    dialog::connect_dialog(window.app_handle(), Some(&origin(own)))?;
    window.close().map_err(|_| Failure::Window)
}

#[cfg(target_os = "linux")]
pub(crate) use dialog::picker_open;

pub fn show_connect(app: &AppHandle) {
    let handle = app.clone();
    if app
        .run_on_main_thread(move || {
            if let Err(error) = dialog::connect_dialog(&handle, None) {
                failure_dialog(&handle, error);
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
            // Make the language transition independent of the test host's browser locale.
            if ("{view}" === "local") localStorage.setItem("torrplay.locale", "en-US");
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
pub(crate) use desktop_window::windows_menu;

pub(crate) fn refresh_language(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    desktop_window::refresh_language(app);
    #[cfg(windows)]
    for label in [crate::window::MAIN_WINDOW, LABEL] {
        if let Some(menu) = app.get_window(label).and_then(|window| window.menu())
            && let Err(error) = desktop_window::refresh_menu(&menu)
        {
            tracing::warn!(%error, "could not update the Windows menu language");
        }
    }
    refresh_window_title(app, None);
}

// Only a settings edit changes the active label. A locale change just
// translates the warning, even if the settings file is now unavailable.
fn refresh_window_title(app: &AppHandle, preferences: Option<&Preferences>) {
    if let Some(title) = app.state::<WindowTarget>().title(preferences)
        && let Some(window) = app.get_window(LABEL)
        && let Err(error) = window.set_title(&title)
    {
        tracing::warn!(%error, "could not refresh the remote window title");
    }
}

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
    fn editing_a_failed_address_does_not_select_an_unrelated_saved_server() {
        let mut prefs = Preferences::default();
        let recent = "https://recent.example";
        let failed = "https://failed.example";
        prefs.last_connected = Some(recent.into());
        assert_eq!(prefs.initial_server(None), (recent, Some(recent)));
        assert_eq!(prefs.initial_server(Some(failed)), (failed, None));
        prefs.saved_servers.push(SavedServer {
            origin: failed.into(),
            name: "Office".into(),
        });
        assert_eq!(prefs.initial_server(Some(failed)), (failed, Some(failed)));
        assert_eq!(prefs.last_connected.as_deref(), Some(recent));
    }

    #[test]
    fn remote_title_uses_saved_name_or_origin_and_preserves_http_warning() {
        let mut preferences = Preferences::default();
        for value in ["https://example.org", "http://192.168.1.20:8642"] {
            let url = address(value).unwrap();
            let suffix = if url.scheme() == "http" {
                format!(
                    " ({})",
                    language("Unencrypted connection", "Соединение без шифрования")
                )
            } else {
                String::new()
            };
            let prefix = if cfg!(windows) && url.scheme() == "http" {
                "⚠ "
            } else {
                ""
            };
            let base = format!("{prefix}{value}{suffix}");
            assert_eq!(preferences.window_title(&url), base);
            preferences.saved_servers.push(SavedServer {
                origin: value.into(),
                name: String::new(),
            });
            assert_eq!(preferences.window_title(&url), base);
            preferences.saved_servers.last_mut().unwrap().name = "Living room".into();
            assert_eq!(
                preferences.window_title(&url),
                format!("{prefix}Living room{suffix}")
            );
        }
    }

    #[test]
    fn active_title_keeps_the_latest_label_without_reloading_preferences() -> anyhow::Result<()> {
        let url = address("http://192.168.1.20:8642").unwrap();
        let mut prefs = Preferences::default();
        prefs.saved_servers.push(SavedServer {
            origin: origin(&url),
            name: "Office".into(),
        });
        let target = WindowTarget::default();
        target.opened(url.clone(), &prefs)?;
        assert_eq!(target.title(None), Some(prefs.window_title(&url)));
        prefs.saved_servers[0].name = "Kitchen".into();
        let updated = prefs.window_title(&url);
        assert_eq!(target.title(Some(&prefs)), Some(updated.clone()));
        prefs.saved_servers.clear();
        assert_eq!(target.title(None), Some(updated));
        assert_eq!(target.title(Some(&prefs)), Some(prefs.window_title(&url)));
        assert_eq!(target.title(None), Some(prefs.window_title(&url)));
        Ok(())
    }

    #[test]
    fn remote_server_settings_require_the_current_format() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("remote-servers.json");
        for unsupported in [
            r#"{"saved_servers":[],"lan_http_approvals":[]}"#,
            r#"{"format_version":0,"saved_servers":[],"lan_http_approvals":[]}"#,
            r#"{"format_version":2,"new_field":[]}"#,
        ] {
            fs::write(&path, unsupported)?;
            let error = Preferences::load(&path).err().expect("unsupported format");
            let failure = Failure::settings(error);
            assert_eq!(failure, Failure::SettingsVersion);
            for actions in [
                MessageDialogButtons::OkCancel,
                MessageDialogButtons::YesNoCancel,
            ] {
                assert!(matches!(
                    failure.dialog_controls(actions),
                    (MessageDialogKind::Warning, MessageDialogButtons::Ok)
                ));
            }
            assert!(failure.message().contains("remote-servers.json"));
            assert!(failure.message().contains('1'));
            assert_eq!(fs::read_to_string(&path)?, unsupported);
        }
        for invalid in ["invalid", r#"{"format_version":1}"#] {
            fs::write(&path, invalid)?;
            let error = Preferences::load(&path).err().expect("invalid settings");
            assert_eq!(Failure::settings(error), Failure::Settings);
            assert_eq!(fs::read_to_string(&path)?, invalid);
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

    #[cfg(unix)]
    #[test]
    fn failed_directory_sync_distinguishes_an_already_published_revocation() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("servers.json");
        let mut settings = Preferences::default();
        let url = address("http://10.1.2.3").unwrap();
        settings.lan_http_approvals.push(origin(&url));
        settings.write(&path)?;
        let warning = settings.forget_approval(&url, |next| {
            next.publish(&path, |_| Err(std::io::Error::other("sync")))
        })?;
        assert_eq!(warning, Some(Failure::RevocationUnconfirmed));
        assert!(!settings.approved(&url));
        assert!(!Preferences::load(&path)?.approved(&url));
        Ok(())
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
        target.opened(server.clone(), &Preferences::default())?;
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

        target.opened(server, &Preferences::default())?;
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
