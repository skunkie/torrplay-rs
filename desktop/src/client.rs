// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The service edition's client: the window on the page of the TorrPlay service that
//! runs on this computer, with no engine of its own. Closing it leaves the service
//! running.

use std::fs::File;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Context;
use network_interface::{NetworkInterface, NetworkInterfaceConfig};
use tauri::{AppHandle, Manager, Url};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use torrplay_settings_file::SettingsFile;

use crate::opening::{self, Request};
use crate::owner;
use crate::window::{self, Notice, Pages};

/// The variable that gives the service its listen address, which tells the client
/// where to find it. The service's default is every interface on port 8642.
const LISTEN_VARIABLE: &str = "TORRPLAY_LISTEN";
const LISTEN_DEFAULT: &str = "[::]:8642";
/// The variable that names another settings file than the service's, so tests can
/// give the client one of their own on a computer with the service installed.
const SETTINGS_FILE_VARIABLE: &str = "TORRPLAY_SETTINGS_FILE";
/// The most the client writes to its log in a run, which starts it afresh.
const LOG_MAX_BYTES: u64 = 1 << 20;
/// How long the service may take to accept a connection before it counts as not
/// answering. One on this computer accepts at once, or refuses at once.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);

/// The client's name in its messages: its executable's in the packages, which ADR 13
/// decides, whatever a development build's file is called.
const NAME: &str = "torrplay-client";

const USAGE: &str = "\
Usage: torrplay-client [TORRENT_FILE | MAGNET_URI]...

Opens the page of the TorrPlay service on this computer, at the port of the
listen address its settings file gives in TORRPLAY_LISTEN [default: [::]:8642]:
/etc/torrplay/torrplay.env, or %ProgramData%\\TorrPlay\\torrplay.env on Windows.
Where the file gives none, TORRPLAY_LISTEN in the client's own environment does,
as it does for the service on Windows. TORRPLAY_SETTINGS_FILE names another
settings file. A torrent file or magnet URI opens on the add page, in the
running client if there is one.

Options:
  -h, --help      Print help
  -V, --version   Print the version
";

/// What the command line asks for.
#[derive(Debug, PartialEq)]
enum Command {
    Open(Vec<Request>),
    Help,
    Version,
}

fn parse(arguments: impl IntoIterator<Item = String>, directory: &Path) -> Result<Command, String> {
    let (options, requests) = opening::split_arguments(arguments, directory, &[]);
    match options.first().map(String::as_str) {
        None => Ok(Command::Open(requests)),
        Some("-h" | "--help") => Ok(Command::Help),
        Some("-V" | "--version") => Ok(Command::Version),
        Some(other) => Err(format!("unexpected argument '{other}'")),
    }
}

enum ListenSource {
    Settings(String),
    Environment,
    Default,
}

impl ListenSource {
    fn label(&self, locale: Option<&str>) -> &str {
        let russian = locale.is_some_and(|locale| locale.starts_with("ru"));
        match self {
            Self::Settings(path) => path,
            Self::Environment if russian => "переменная среды TORRPLAY_LISTEN",
            Self::Environment => "the client's own environment",
            Self::Default if russian => "адрес по умолчанию",
            Self::Default => "the default",
        }
    }
}

/// The service's listen address, with where it came from for messages: the one in the
/// settings file at `settings`, or else `own`, the client's own `TORRPLAY_LISTEN`, or
/// else the default. That is the service's order on Windows, where both inherit the
/// system's environment, so a system-wide variable cannot part them. A settings file
/// that is there but cannot be read is an error, since its address would otherwise
/// give way to another unseen.
fn service_listen(
    own: Option<String>,
    settings: Option<&Path>,
) -> anyhow::Result<(String, ListenSource)> {
    if let Some(path) = settings {
        let file = SettingsFile::read(path).with_context(|| {
            format!(
                "the service's settings file, {}, cannot be read",
                path.display()
            )
        })?;
        if let Some(listen) = file.as_ref().and_then(|file| file.get(LISTEN_VARIABLE)) {
            return Ok((
                listen.to_owned(),
                ListenSource::Settings(path.display().to_string()),
            ));
        }
    }
    if let Some(own) = own {
        return Ok((own, ListenSource::Environment));
    }
    Ok((LISTEN_DEFAULT.to_owned(), ListenSource::Default))
}

/// The service's page and the address it is at, from its listen address, `listen`.
fn service_url(listen: &str) -> anyhow::Result<(Url, SocketAddr)> {
    let listening: SocketAddr = listen
        .parse()
        .with_context(|| format!("{LISTEN_VARIABLE} is not an address and port: {listen}"))?;
    let url = window::window_url(listening)?;
    let address = url
        .socket_addrs(|| None)
        .ok()
        .and_then(|addresses| addresses.into_iter().next())
        .context("the service's page has no address")?;
    Ok((url, address))
}

fn service_url_error(error: &anyhow::Error, source: &ListenSource, locale: Option<&str>) -> String {
    let label = source.label(locale);
    if error.is::<std::net::AddrParseError>()
        && locale.is_some_and(|locale| locale.starts_with("ru"))
    {
        return format!("Не удалось прочитать адрес службы ({label}). Укажите IP-адрес и порт.");
    }
    format!("{LISTEN_VARIABLE} from {label}: {error:#}")
}

// Verify local assignment before sending any traffic to the configured address.
fn probe_service(
    address: SocketAddr,
    interfaces: impl FnOnce() -> network_interface::Result<Vec<NetworkInterface>>,
    connect: impl FnOnce(&SocketAddr, Duration) -> std::io::Result<TcpStream>,
) -> anyhow::Result<bool> {
    owner::require_local(address.ip(), interfaces)?;
    Ok(connect(&address, ANSWER_TIMEOUT).is_ok())
}

/// How to start the service, in the selected language. On Linux it is `restart`,
/// which starts a stopped unit and one waiting out its restart backoff at once,
/// while `start` waits for the backoff.
fn how_to_start(locale: Option<&str>) -> &'static str {
    let russian = locale.is_some_and(|locale| locale.starts_with("ru"));
    if cfg!(target_os = "linux") {
        if russian {
            "Запустите её командой: sudo systemctl restart torrplay"
        } else {
            "Start it with: sudo systemctl restart torrplay"
        }
    } else if cfg!(windows) {
        if russian {
            "Запустите её в окне «Службы» или командой: sc start torrplay"
        } else {
            "Start it in Services, or with: sc start torrplay"
        }
    } else if russian {
        "Запустите службу TorrPlay на этом компьютере."
    } else {
        "Start the TorrPlay service on this computer."
    }
}

/// Why the client does not open what answers at the service's address. On Linux a
/// program of the user's own would have passed, so there the message says so.
fn not_the_service(locale: Option<&str>) -> &'static str {
    let russian = locale.is_some_and(|locale| locale.starts_with("ru"));
    match (cfg!(target_os = "linux"), russian) {
        (true, true) => {
            "Программа запущена не от вашего имени и не от имени службы TorrPlay. \
             Клиент не открыл её страницу, поскольку она могла бы получить доступ \
             к данным для входа в TorrPlay."
        }
        (true, false) => {
            "Neither the TorrPlay service nor you started it, so the client does not open \
             it: its page could access your TorrPlay sign-in information."
        }
        (false, true) => {
            "Это не служба TorrPlay. Клиент не открыл страницу этой программы, поскольку \
             она могла бы получить доступ к данным для входа в TorrPlay."
        }
        (false, false) => {
            "It is not the TorrPlay service, so the client does not open it: its page \
             could access your TorrPlay sign-in information."
        }
    }
}

/// Logs `message` and shows it under `notice`, then ends the client, since nothing
/// shows standard error to someone who opened it from a menu.
fn fail(app: &AppHandle, notice: Notice, message: &str) {
    tracing::error!(message, "the client cannot go on");
    eprintln!("{NAME}: {message}");
    app.dialog()
        .message(message)
        .title(window::notice_text(
            notice,
            crate::window::locale().as_deref(),
        ))
        .kind(MessageDialogKind::Error)
        .blocking_show();
    app.exit(1);
}

fn service_error_message(error: &anyhow::Error, locale: Option<&str>) -> String {
    if error.is::<network_interface::Error>() {
        tracing::error!(error = %format_args!("{error:#}"), "could not enumerate local addresses");
        return if locale.is_some_and(|locale| locale.starts_with("ru")) {
            "Не удалось определить IP-адреса этого компьютера.".into()
        } else {
            "Could not determine this computer's IP addresses.".into()
        };
    }
    let Some(owner::NonLocalAddress(ip)) = error.downcast_ref() else {
        return format!("{error:#}");
    };
    if locale.is_some_and(|locale| locale.starts_with("ru")) {
        format!("Адрес {ip} не принадлежит этому компьютеру. Проверьте TORRPLAY_LISTEN.")
    } else {
        format!("The address {ip} does not belong to this computer. Check TORRPLAY_LISTEN.")
    }
}

fn verify_service(app: &AppHandle, url: &Url, address: SocketAddr, source: &ListenSource) -> bool {
    let locale = crate::window::locale();
    let source = source.label(locale.as_deref());
    match probe_service(address, NetworkInterface::show, TcpStream::connect_timeout) {
        Ok(true) => {}
        Ok(false) => {
            let message = format!("{url} ({source})\n\n{}", how_to_start(locale.as_deref()));
            fail(app, Notice::ServiceNotAnswering, &message);
            return false;
        }
        Err(error) => {
            let reason = service_error_message(&error, locale.as_deref());
            fail(
                app,
                Notice::ClientCouldNotStart,
                &format!("{url} ({source})\n\n{reason}"),
            );
            return false;
        }
    }
    match owner::trusted(address) {
        Ok(true) => true,
        Ok(false) => {
            let message = format!("{url}\n\n{}", not_the_service(locale.as_deref()));
            fail(app, Notice::NotTheService, &message);
            false
        }
        Err(error) => {
            let error = error.context("checking who listens at the service's address");
            fail(
                app,
                Notice::ClientCouldNotStart,
                &service_error_message(&error, locale.as_deref()),
            );
            false
        }
    }
}

/// Opens the service's page, or says why it cannot.
fn open(app: &AppHandle) {
    let own = std::env::var(LISTEN_VARIABLE).ok();
    let settings = std::env::var_os(SETTINGS_FILE_VARIABLE)
        .map(PathBuf::from)
        .or_else(torrplay_settings_file::location);
    let (listen, source) = match service_listen(own, settings.as_deref()) {
        Ok(found) => found,
        Err(error) => return fail(app, Notice::ClientCouldNotStart, &format!("{error:#}")),
    };
    let (url, address) = match service_url(&listen) {
        Ok(target) => target,
        Err(error) => {
            let message = service_url_error(&error, &source, crate::window::locale().as_deref());
            return fail(app, Notice::ClientCouldNotStart, &message);
        }
    };
    if !verify_service(app, &url, address, &source) {
        return;
    }
    #[cfg(feature = "service-player")]
    if address.ip().is_loopback()
        && let Err(error) = app
            .path()
            .app_local_data_dir()
            .map_err(Into::into)
            .and_then(|data| crate::player_choice::NativePlayers::attach(app, url.clone(), &data))
    {
        tracing::warn!(%error, "could not enable native player choices for the local service");
    }
    tracing::info!(%url, source = source.label(None), "opening the service's page");
    if let Err(error) = window::open_window(app, url) {
        fail(app, Notice::ClientCouldNotStart, &format!("{error:#}"));
    }
}

/// A file that takes at most `limit` bytes, and drops what comes after.
struct Capped {
    file: File,
    left: u64,
}

impl Write for Capped {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let taken = bytes
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        self.file.write_all(&bytes[..taken])?;
        self.left -= taken as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// Logs to standard error and to `client.log` in the client's log directory, which
/// each run starts afresh, so what went wrong last is there to read.
fn start_logging(app: &AppHandle) {
    use tracing_subscriber::fmt::writer::MakeWriterExt;
    let file = app.path().app_log_dir().and_then(|directory| {
        std::fs::create_dir_all(&directory)?;
        Ok(File::create(directory.join("client.log"))?)
    });
    let builder = tracing_subscriber::fmt().with_ansi(false);
    let started = match file {
        Ok(file) => {
            let capped = Mutex::new(Capped {
                file,
                left: LOG_MAX_BYTES,
            });
            builder.with_writer(capped.and(std::io::stderr)).try_init()
        }
        Err(error) => {
            eprintln!("{NAME}: the client's log cannot be written: {error}");
            builder.with_writer(std::io::stderr).try_init()
        }
    };
    if let Err(error) = started {
        eprintln!("{NAME}: logging cannot start: {error}");
    }
}

/// The client's entry point.
pub fn main() -> ExitCode {
    let directory = std::env::current_dir().unwrap_or_default();
    let requests = match parse(std::env::args().skip(1), &directory) {
        Ok(Command::Open(requests)) => requests,
        Ok(Command::Help) => {
            print!("{USAGE}");
            #[cfg(any(target_os = "linux", windows))]
            println!("{}", crate::help_viewer::USAGE_OPTION);
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            println!("{NAME} {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("{NAME}: {error}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(requests) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{NAME}: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_instance;

fn run(requests: Vec<Request>) -> anyhow::Result<()> {
    let app = tauri::Builder::default();
    #[cfg(not(target_os = "linux"))]
    let app = app.plugin(tauri_plugin_single_instance::init(
        |app, arguments, directory| {
            let (_, requests) =
                opening::split_arguments(arguments.into_iter().skip(1), Path::new(&directory), &[]);
            if let Some(window) = app.get_webview_window(window::MAIN_WINDOW) {
                window::bring_forward(&window);
            }
            for request in requests {
                window::open_request(app, request);
            }
        },
    ));
    let app = app
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init());
    #[cfg(target_os = "linux")]
    let app = app.plugin(tauri_plugin_shell::init());
    #[cfg(feature = "service-player")]
    let app = app.invoke_handler(tauri::generate_handler![
        crate::client_language::set_client_language,
        crate::player_choice::player_choice,
        opening::pick_torrent_file
    ]);
    #[cfg(not(feature = "service-player"))]
    let app = app.invoke_handler(tauri::generate_handler![
        crate::client_language::set_client_language,
        opening::pick_torrent_file
    ]);
    let app = app
        .manage(Pages::default())
        .setup(move |app| {
            let handle = app.handle().clone();
            #[cfg(target_os = "linux")]
            crate::linux_title_bar::set_desktop_id(&handle.config().identifier);
            crate::client_language::restore(&handle);
            start_logging(&handle);
            for request in requests {
                window::open_request(&handle, request);
            }
            // Off the window's thread, since a dialog waits there for an answer.
            std::thread::spawn(move || open(&handle));
            Ok(())
        })
        .build(crate::context())
        .context("starting the client")?;
    #[cfg(target_os = "linux")]
    let Some(_instance) = linux_instance::acquire(app.handle())? else {
        app.cleanup_before_exit();
        return Ok(());
    };
    #[cfg(feature = "service-player")]
    let mut finishing_player = false;
    app.run(move |_app, _event| {
        if matches!(&_event, tauri::RunEvent::Exit) {
            crate::client_language::finish(_app);
        }
        #[cfg(feature = "service-player")]
        if let tauri::RunEvent::ExitRequested {
            code: None, api, ..
        } = &_event
            && _app
                .try_state::<crate::player_choice::NativePlayers>()
                .is_some()
        {
            api.prevent_exit();
            if !std::mem::replace(&mut finishing_player, true) {
                let app = _app.clone();
                tauri::async_runtime::spawn(async move {
                    if let Some(players) = app.try_state::<crate::player_choice::NativePlayers>() {
                        let shutdown = players.shutdown(std::future::pending());
                        match tokio::time::timeout(Duration::from_secs(15), shutdown).await {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => tracing::warn!(%error, "could not finish TorrPlayer before exiting"),
                            Err(error) => tracing::warn!(%error, "timed out finishing TorrPlayer before exiting"),
                        }
                    }
                    app.exit(0);
                });
            }
        }
        // How macOS asks an application to open something, rather than a command line.
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Opened { urls } = _event {
            for request in urls.iter().filter_map(opening::request_of_url) {
                window::open_request(_app, request);
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::path::PathBuf;

    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn the_command_line_names_only_what_to_open() {
        let here = Path::new("/here");
        assert_eq!(
            parse(strings(&["invented.torrent"]), here),
            Ok(Command::Open(vec![Request::File(PathBuf::from(
                "/here/invented.torrent"
            ))]))
        );
        assert_eq!(parse(strings(&["--help"]), here), Ok(Command::Help));
        assert_eq!(parse(strings(&["-V"]), here), Ok(Command::Version));
        // The service's options are the service's, not the client's.
        assert!(parse(strings(&["--data-dir", "/data"]), here).is_err());
        assert!(parse(strings(&["invented.mkv"]), here).is_err());
    }

    #[test]
    fn the_service_is_found_at_its_listen_port_on_loopback() -> anyhow::Result<()> {
        let (url, address) = service_url(LISTEN_DEFAULT)?;
        assert_eq!(url.as_str(), "http://127.0.0.1:8642/");
        assert_eq!(address.to_string(), "127.0.0.1:8642");
        assert_eq!(
            service_url("0.0.0.0:9000")?.0.as_str(),
            "http://127.0.0.1:9000/"
        );
        assert!(service_url("every interface").is_err());
        Ok(())
    }

    #[test]
    fn the_local_service_rejects_other_hosts_before_probing() -> anyhow::Result<()> {
        for listen in [
            "192.0.2.1:8642",
            "[2001:db8::1]:8642",
            "[::ffff:192.0.2.1]:8642",
        ] {
            let (_, address) = service_url(listen)?;
            let result = probe_service(
                address,
                || Ok(vec![]),
                |_, _| panic!("unexpected probe of {listen}"),
            );
            assert!(
                result.unwrap_err().is::<owner::NonLocalAddress>(),
                "{listen}"
            );
        }
        for listen in ["[::1]:8642", "[::ffff:127.0.0.1]:8642"] {
            let (_, address) = service_url(listen)?;
            assert!(!probe_service(
                address,
                || panic!("loopback needs no interface lookup"),
                |_, _| Err(std::io::ErrorKind::ConnectionRefused.into())
            )?);
        }
        Ok(())
    }

    #[test]
    fn malformed_service_addresses_use_the_system_language() {
        let error = service_url("every interface").unwrap_err();
        let source = ListenSource::Environment;
        assert_eq!(
            service_url_error(&error, &source, Some("ru-RU")),
            "Не удалось прочитать адрес службы (переменная среды TORRPLAY_LISTEN). Укажите IP-адрес и порт."
        );
        assert!(
            service_url_error(&error, &source, Some("en")).contains("the client's own environment")
        );
    }

    #[test]
    fn service_address_sources_use_the_system_language() -> anyhow::Result<()> {
        let (_, environment) = service_listen(Some("192.0.2.1:8642".into()), None)?;
        let (_, default) = service_listen(None, None)?;
        assert_eq!(
            environment.label(Some("ru-RU")),
            "переменная среды TORRPLAY_LISTEN"
        );
        assert_eq!(default.label(Some("ru")), "адрес по умолчанию");
        assert_eq!(
            environment.label(Some("en")),
            "the client's own environment"
        );
        assert_eq!(default.label(None), "the default");
        Ok(())
    }

    #[test]
    fn the_listen_address_comes_from_the_settings_then_the_client_then_the_default()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let settings = directory.path().join("torrplay.env");
        std::fs::write(&settings, "TORRPLAY_LISTEN=[::]:9000\n")?;
        let own = || Some("127.0.0.1:9100".to_owned());
        let (listen, source) = service_listen(own(), Some(&settings))?;
        assert_eq!(
            listen, "[::]:9000",
            "the settings file before the environment"
        );
        for language in ["en", "ru"] {
            assert_eq!(source.label(Some(language)), settings.display().to_string());
        }
        std::fs::write(&settings, "# Nothing set\n")?;
        assert_eq!(service_listen(own(), Some(&settings))?.0, "127.0.0.1:9100");
        assert_eq!(service_listen(None, Some(&settings))?.0, LISTEN_DEFAULT);
        let missing = directory.path().join("missing.env");
        assert_eq!(service_listen(own(), Some(&missing))?.0, "127.0.0.1:9100");
        assert_eq!(service_listen(None, Some(&missing))?.0, LISTEN_DEFAULT);
        assert_eq!(service_listen(None, None)?.0, LISTEN_DEFAULT);
        Ok(())
    }

    #[test]
    fn a_settings_file_that_cannot_be_read_is_an_error() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        // A directory where the file belongs cannot be read as one, whoever runs this.
        let unreadable = directory.path().join("torrplay.env");
        std::fs::create_dir(&unreadable)?;
        let error = service_listen(None, Some(&unreadable)).map(|(listen, _)| listen);
        assert!(error.is_err(), "{error:?}");
        Ok(())
    }

    #[test]
    fn the_log_stops_at_its_limit() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("client.log");
        let mut log = Capped {
            file: File::create(&path)?,
            left: 5,
        };
        assert_eq!(log.write(b"0123")?, 4);
        assert_eq!(log.write(b"4567")?, 4, "the rest is dropped, not an error");
        log.flush()?;
        assert_eq!(std::fs::read(&path)?, b"01234");
        Ok(())
    }

    #[test]
    fn a_service_answers_only_while_it_listens() -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        assert!(probe_service(
            address,
            NetworkInterface::show,
            TcpStream::connect_timeout
        )?);
        drop(listener);
        assert!(!probe_service(
            address,
            NetworkInterface::show,
            TcpStream::connect_timeout
        )?);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_listener_of_this_users_own_is_trusted() -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        assert!(owner::trusted(listener.local_addr()?)?);
        Ok(())
    }

    #[test]
    fn address_rejection_follows_the_selected_language_at_both_checks() -> anyhow::Result<()> {
        let ip = "192.0.2.1".parse()?;
        let error = anyhow::Error::new(owner::NonLocalAddress(ip));
        for error in [
            anyhow::Error::new(owner::NonLocalAddress(ip)),
            error.context("checking ownership"),
        ] {
            let english = service_error_message(&error, Some("en-US"));
            assert_eq!(service_error_message(&error, None), english);
            assert_eq!(
                english,
                "The address 192.0.2.1 does not belong to this computer. Check TORRPLAY_LISTEN."
            );
            assert_eq!(
                service_error_message(&error, Some("ru-RU")),
                "Адрес 192.0.2.1 не принадлежит этому компьютеру. Проверьте TORRPLAY_LISTEN."
            );
        }
        let error = anyhow::Error::new(network_interface::Error::GetIfAddrsError(
            "fixture".into(),
            1,
        ))
        .context("checking ownership");
        assert_eq!(
            service_error_message(&error, Some("ru")),
            "Не удалось определить IP-адреса этого компьютера."
        );
        assert_eq!(
            service_error_message(&error, None),
            "Could not determine this computer's IP addresses."
        );
        Ok(())
    }

    #[test]
    fn how_to_start_the_service_follows_the_selected_language() {
        for message in [how_to_start, not_the_service] {
            let english = message(Some("en-US"));
            assert_eq!(message(None), english);
            assert_ne!(message(Some("ru-RU")), english);
        }
    }
}
