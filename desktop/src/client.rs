// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The service client opens local and remote TorrPlay windows. It owns no
//! engine, and closing it leaves the services running.

use std::fs::File;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Context;
use tauri::{AppHandle, Manager, Url};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use torrplay_settings_file::SettingsFile;

use crate::opening::{self, Request};
use crate::owner;
use crate::window::{self, Notice, Pages};

#[cfg(target_os = "linux")]
mod linux_instance;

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

fn usage() -> String {
    let (remote_usage, remote_options) = if cfg!(any(target_os = "linux", windows)) {
        (
            "       torrplay-client --server ORIGIN [--allow-lan-http]\n",
            concat!(
                "  --server ORIGIN  Connect to a remote TorrPlay server\n",
                "  --allow-lan-http  Remember approval for the private HTTP origin\n",
            ),
        )
    } else {
        ("", "")
    };
    format!(
        "\
Usage: torrplay-client [TORRENT_FILE | MAGNET_URI]...
{remote_usage}
Opens the page of the TorrPlay service on this computer, at the port of the
listen address its settings file gives in TORRPLAY_LISTEN [default: [::]:8642]:
/etc/torrplay/torrplay.env, or %ProgramData%\\TorrPlay\\torrplay.env on Windows.
Where the file gives none, TORRPLAY_LISTEN in the client's own environment does,
as it does for the service on Windows. TORRPLAY_SETTINGS_FILE names another
settings file. A torrent file or magnet URI opens on the add page, in the
running client if there is one.

Options:
{remote_options}  -h, --help      Print help
  -V, --version   Print the version
"
    )
}

/// What the command line asks for.
#[derive(Debug, PartialEq)]
enum Command {
    Open(Vec<Request>),
    #[cfg(any(windows, target_os = "linux"))]
    Remote(Result<crate::remote::Target, crate::remote::Failure>),
    Help,
    Version,
}

fn parse(arguments: impl IntoIterator<Item = String>, directory: &Path) -> Result<Command, String> {
    #[cfg(any(windows, target_os = "linux"))]
    let with_values = &["--server"];
    #[cfg(not(any(windows, target_os = "linux")))]
    let with_values = &[];
    let (options, requests) = opening::split_arguments(arguments, directory, with_values);
    #[cfg(any(windows, target_os = "linux"))]
    if let Some(remote) = crate::remote::parse(&options, !requests.is_empty()) {
        return Ok(Command::Remote(remote));
    }
    match options.first().map(String::as_str) {
        None => Ok(Command::Open(requests)),
        Some("-h" | "--help") => Ok(Command::Help),
        Some("-V" | "--version") => Ok(Command::Version),
        Some(other) => Err(format!("unexpected argument '{other}'")),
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
) -> anyhow::Result<(String, String)> {
    if let Some(path) = settings {
        let file = SettingsFile::read(path).with_context(|| {
            format!(
                "the service's settings file, {}, cannot be read",
                path.display()
            )
        })?;
        if let Some(listen) = file.as_ref().and_then(|file| file.get(LISTEN_VARIABLE)) {
            return Ok((listen.to_owned(), path.display().to_string()));
        }
    }
    if let Some(own) = own {
        return Ok((own, "the client's own environment".to_owned()));
    }
    Ok((LISTEN_DEFAULT.to_owned(), "the default".to_owned()))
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

/// Whether something accepts connections at `address`.
fn answers(address: SocketAddr) -> bool {
    TcpStream::connect_timeout(&address, ANSWER_TIMEOUT).is_ok()
}

/// How to start the service in the client language. On Linux it is `restart`,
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
            "Её запустила не служба TorrPlay и не вы, поэтому клиент не открывает её: \
             страница могла бы прочитать ваш вход в TorrPlay."
        }
        (true, false) => {
            "Neither the TorrPlay service nor you started it, so the client does not open \
             it: its page could read your TorrPlay sign-in."
        }
        (false, true) => {
            "Это не служба TorrPlay, поэтому клиент не открывает её: страница могла бы \
             прочитать ваш вход в TorrPlay."
        }
        (false, false) => {
            "It is not the TorrPlay service, so the client does not open it: its page \
             could read your TorrPlay sign-in."
        }
    }
}

#[derive(Default)]
struct LocalOpening(AtomicBool);

#[cfg(any(feature = "service-player", target_os = "linux"))]
#[derive(Default)]
struct ClientLaunches(Mutex<LaunchQueue>);

#[cfg(any(feature = "service-player", target_os = "linux"))]
#[derive(Default)]
struct LaunchQueue {
    phase: ShutdownPhase,
    pending: Vec<Command>,
    budget: opening::launches::Budget,
    #[cfg(target_os = "linux")]
    closed: bool,
}

#[cfg(any(feature = "service-player", target_os = "linux"))]
impl LaunchQueue {
    fn accept(&mut self, command: Command) -> bool {
        #[cfg(target_os = "linux")]
        if self.closed {
            return false;
        }
        let bytes = match &command {
            Command::Open(requests) => opening::launches::request_bytes(requests),
            #[cfg(any(windows, target_os = "linux"))]
            Command::Remote(target) => crate::remote::launch_bytes(target),
            Command::Help | Command::Version => 0,
        };
        if !self.budget.admit(bytes) {
            return false;
        }
        self.pending.push(command);
        true
    }

    fn drain(&mut self) -> Vec<Command> {
        self.budget = Default::default();
        std::mem::take(&mut self.pending)
    }

    #[cfg(target_os = "linux")]
    // The same lock protects acknowledgement and the final exit decision.
    fn close_if_idle(&mut self, opening: bool) -> bool {
        #[cfg(feature = "service-player")]
        if self.phase == ShutdownPhase::Finishing {
            return false;
        }
        if opening || !self.pending.is_empty() {
            self.phase = ShutdownPhase::Idle;
            return false;
        }
        self.closed = true;
        true
    }
}

#[cfg(any(feature = "service-player", target_os = "linux"))]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ShutdownPhase {
    #[default]
    Idle,
    #[cfg(feature = "service-player")]
    Finishing,
    #[cfg(feature = "service-player")]
    ExitPending,
}

#[cfg(any(feature = "service-player", target_os = "linux"))]
fn launch_queue(app: &AppHandle) -> std::sync::MutexGuard<'_, LaunchQueue> {
    app.state::<ClientLaunches>()
        .inner()
        .0
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

#[cfg(any(feature = "service-player", target_os = "linux"))]
fn dispatch_launches(app: &AppHandle) {
    let pending = {
        let mut queue = launch_queue(app);
        if queue.phase != ShutdownPhase::Idle {
            return;
        }
        queue.drain()
    };
    for command in pending {
        route(app, command);
    }
}

#[cfg(any(feature = "service-player", target_os = "linux"))]
fn has_client_window_or_opening(app: &AppHandle) -> bool {
    app.state::<LocalOpening>().0.load(Ordering::Acquire) || !app.windows().is_empty()
}

/// A standalone picker can be the last window after a connection error.
#[cfg(any(windows, target_os = "linux"))]
pub fn exit_if_idle(app: &AppHandle, status: i32) {
    if app.get_window(crate::remote::LABEL).is_none()
        && app.get_webview_window(window::MAIN_WINDOW).is_none()
        && !app.state::<LocalOpening>().0.load(Ordering::Acquire)
    {
        app.exit(status);
    }
}

/// Reports why the local window could not open.
pub(crate) fn fail(app: &AppHandle, notice: Notice, message: &str) {
    tracing::error!(message, "the client cannot go on");
    eprintln!("{NAME}: {message}");
    let dialog = app
        .dialog()
        .message(message)
        .title(window::notice_text(
            notice,
            crate::window::locale().as_deref(),
        ))
        .kind(MessageDialogKind::Error);
    #[cfg(any(windows, target_os = "linux"))]
    {
        let close = crate::remote::language("Close", "Закрыть");
        let handle = app.clone();
        dialog
            .buttons(tauri_plugin_dialog::MessageDialogButtons::OkCancelCustom(
                crate::remote::connect_label().into(),
                close.into(),
            ))
            .show(move |connect| {
                if connect {
                    crate::remote::show_connect(&handle);
                } else {
                    exit_if_idle(&handle, 1);
                }
            });
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        dialog.blocking_show();
        app.exit(1);
    }
}

fn verify_service(app: &AppHandle, url: &Url, address: SocketAddr, source: &str) -> bool {
    let locale = crate::window::locale();
    if !answers(address) {
        let message = format!("{url} ({source})\n\n{}", how_to_start(locale.as_deref()));
        fail(app, Notice::ServiceNotAnswering, &message);
        return false;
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
            fail(app, Notice::ClientCouldNotStart, &format!("{error:#}"));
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
    let found = service_listen(own, settings.as_deref()).and_then(|(listen, source)| {
        let (url, address) =
            service_url(&listen).with_context(|| format!("{LISTEN_VARIABLE} from {source}"))?;
        Ok((url, address, source))
    });
    let (url, address, source) = match found {
        Ok(found) => found,
        Err(error) => return fail(app, Notice::ClientCouldNotStart, &format!("{error:#}")),
    };
    if !verify_service(app, &url, address, &source) {
        return;
    }
    #[cfg(feature = "service-player")]
    {
        use crate::player_choice::NativePlayers;
        let retirement =
            tauri::async_runtime::block_on(NativePlayers::retire_service_origin(app, &url));
        if !matches!(&retirement, Ok(false)) && !verify_service(app, &url, address, &source) {
            return;
        }
        let players = retirement.and_then(|_| {
            if address.ip().is_loopback() {
                NativePlayers::attach(app, url.clone(), &app.path().app_local_data_dir()?)?;
            }
            Ok(())
        });
        if let Err(error) = players {
            tracing::warn!(%error, "could not enable native player choices for the local service");
        }
    }
    tracing::info!(%url, source, "opening the service's page");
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
    let command = match parse(std::env::args().skip(1), &directory) {
        Ok(Command::Help) => {
            print!("{}", usage());
            #[cfg(any(target_os = "linux", windows))]
            {
                println!("{}", crate::help_viewer::USAGE_OPTION);
                crate::remote::print_cli_disclosure();
            }
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            println!("{NAME} {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("{NAME}: {error}\n\n{}", usage());
            return ExitCode::from(2);
        }
        Ok(command) => command,
    };
    match run(command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{NAME}: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn route(app: &AppHandle, command: Command) {
    let requests = match command {
        Command::Open(requests) => requests,
        #[cfg(any(windows, target_os = "linux"))]
        Command::Remote(target) => return crate::remote::launch(app, target),
        Command::Help | Command::Version => return,
    };
    for request in requests {
        window::open_request(app, request);
    }
    if let Some(window) = app.get_webview_window(window::MAIN_WINDOW) {
        window::bring_forward(&window);
    } else if !app.state::<LocalOpening>().0.swap(true, Ordering::AcqRel) {
        let handle = app.clone();
        // The service probe and ownership check must stay off the window thread.
        std::thread::spawn(move || {
            open(&handle);
            handle
                .state::<LocalOpening>()
                .0
                .store(false, Ordering::Release);
        });
    }
}

fn run(command: Command) -> anyhow::Result<()> {
    // Register the singleton before the rest of the app starts.
    let app = tauri::Builder::default();
    #[cfg(target_os = "linux")]
    let app = app.plugin(linux_instance::plugin());
    #[cfg(not(target_os = "linux"))]
    let app = app.plugin(tauri_plugin_single_instance::init(
        |app, arguments, directory| match parse(
            arguments.into_iter().skip(1),
            Path::new(&directory),
        ) {
            Ok(Command::Help | Command::Version) => {}
            Ok(command) => {
                let handle = app.clone();
                #[cfg(feature = "service-player")]
                let dispatch = {
                    if !launch_queue(app).accept(command) {
                        // The Windows single-instance plugin offers no negative acknowledgement.
                        tracing::warn!("client launch queue is full");
                        return;
                    }
                    app.run_on_main_thread(move || dispatch_launches(&handle))
                };
                #[cfg(not(feature = "service-player"))]
                let dispatch = app.run_on_main_thread(move || route(&handle, command));
                if dispatch.is_err() {
                    tracing::warn!("could not dispatch a client launch");
                }
            }
            Err(_) => tracing::warn!("a client launch supplied invalid arguments"),
        },
    ));
    let app = app
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init());
    #[cfg(target_os = "linux")]
    let app = app.plugin(tauri_plugin_shell::init());
    #[cfg(any(windows, target_os = "linux"))]
    let app = app.manage(crate::remote::WindowTarget::default());
    #[cfg(windows)]
    let app = app.on_menu_event(|app, event| crate::remote::menu_action(app, event.id().as_ref()));
    #[cfg(any(feature = "service-player", target_os = "linux"))]
    let app = app.manage(ClientLaunches::default());
    let app = app.invoke_handler(tauri::generate_handler![
        #[cfg(feature = "service-player")]
        crate::player_choice::player_choice,
        crate::client_language::set_client_language,
        opening::pick_torrent_file
    ]);
    let app = app
        .manage(Pages::default())
        .manage(LocalOpening::default())
        .setup(move |app| {
            let handle = app.handle().clone();
            start_logging(&handle);
            #[cfg(target_os = "linux")]
            crate::linux_title_bar::set_desktop_id(&handle.config().identifier);
            crate::client_language::restore(&handle);
            route(&handle, command);
            Ok(())
        })
        .build(crate::context())
        .context("starting the client")?;
    app.run(move |_app, _event| {
        if matches!(&_event, tauri::RunEvent::Exit) {
            crate::client_language::finish(_app);
        }
        // The native GTK picker is not counted among Tauri windows.
        #[cfg(target_os = "linux")]
        if let tauri::RunEvent::ExitRequested {
            code: None, api, ..
        } = &_event
            && crate::remote::picker_open()
        {
            api.prevent_exit();
            return;
        }
        // Both last-window closure and explicit picker dismissal must drain
        // local playback. Preserve the status on the final, queued exit.
        #[cfg(feature = "service-player")]
        if let tauri::RunEvent::ExitRequested { code, api, .. } = &_event
            && (code.is_none() || launch_queue(_app).phase != ShutdownPhase::ExitPending)
            && let Some(players) = crate::player_choice::NativePlayers::current(_app)
        {
            api.prevent_exit();
            let mut queue = launch_queue(_app);
            if queue.phase == ShutdownPhase::Idle {
                queue.phase = ShutdownPhase::Finishing;
                let status = code.unwrap_or(0);
                let app = _app.clone();
                tauri::async_runtime::spawn(async move {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
                    if let Err(error) = players.shutdown(tokio::time::sleep_until(deadline)).await {
                        tracing::warn!(%error, "could not finish TorrPlayer before exiting");
                    }
                    let handle = app.clone();
                    if app
                        .run_on_main_thread(move || {
                            let opening = has_client_window_or_opening(&handle);
                            let exiting = {
                                let mut queue = launch_queue(&handle);
                                let exiting = queue.pending.is_empty() && !opening;
                                queue.phase = if exiting {
                                    ShutdownPhase::ExitPending
                                } else {
                                    ShutdownPhase::Idle
                                };
                                exiting
                            };
                            if exiting {
                                handle.exit(status);
                            } else {
                                dispatch_launches(&handle);
                            }
                        })
                        .is_err()
                    {
                        tracing::warn!("could not dispatch launches after TorrPlayer settled");
                    }
                });
            }
            return;
        }
        #[cfg(all(feature = "service-player", not(target_os = "linux")))]
        if let tauri::RunEvent::ExitRequested {
            code: Some(_), api, ..
        } = &_event
        {
            let opening = has_client_window_or_opening(_app);
            let mut queue = launch_queue(_app);
            // The explicit exit is a separate event. A singleton launch may
            // already have arrived by the time it is handled.
            if queue.phase == ShutdownPhase::ExitPending && (!queue.pending.is_empty() || opening) {
                api.prevent_exit();
                queue.phase = ShutdownPhase::Idle;
                drop(queue);
                dispatch_launches(_app);
            }
        }
        #[cfg(target_os = "linux")]
        if let tauri::RunEvent::ExitRequested { api, .. } = &_event {
            let opening = has_client_window_or_opening(_app);
            if !launch_queue(_app).close_if_idle(opening) {
                api.prevent_exit();
                dispatch_launches(_app);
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

    #[cfg(target_os = "linux")]
    #[test]
    fn closing_launch_admission_never_acknowledges_a_discarded_request() -> anyhow::Result<()> {
        let command = || {
            parse(
                strings(&["--server", "https://remote.example"]),
                Path::new("/"),
            )
            .map_err(anyhow::Error::msg)
        };
        let mut queue = LaunchQueue::default();
        assert!(queue.accept(command()?));
        assert!(
            !queue.close_if_idle(false),
            "an acknowledged launch keeps the instance alive"
        );
        assert_eq!(queue.drain(), vec![command()?]);
        for _ in 0..opening::launches::MAX_COUNT {
            assert!(queue.accept(Command::Open(Vec::new())));
        }
        assert!(!queue.accept(command()?));
        assert!(!queue.close_if_idle(false));
        assert_eq!(queue.drain().len(), opening::launches::MAX_COUNT);
        assert!(!queue.accept(Command::Open(vec![Request::Magnet(
            "x".repeat(opening::launches::MAX_BYTES)
        )])));
        assert!(queue.accept(command()?));
        assert_eq!(queue.drain(), vec![command()?]);
        assert!(queue.close_if_idle(false));
        assert!(
            !queue.accept(command()?),
            "the launcher must retry after admission closes"
        );
        assert!(queue.pending.is_empty());
        Ok(())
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
    fn usage_lists_remote_options_only_where_the_client_accepts_them() {
        let usage = usage();
        let supports_remote = cfg!(any(target_os = "linux", windows));
        assert_eq!(usage.contains("--server"), supports_remote);
        assert_eq!(usage.contains("--allow-lan-http"), supports_remote);
        let command = parse(
            strings(&["--server", "http://192.168.0.1:8642", "--allow-lan-http"]),
            Path::new("/here"),
        );
        #[cfg(any(target_os = "linux", windows))]
        assert!(matches!(command, Ok(Command::Remote(Ok(_)))));
        #[cfg(not(any(target_os = "linux", windows)))]
        assert!(command.is_err());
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
        assert_eq!(source, settings.display().to_string(), "named in messages");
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
        assert!(answers(address));
        drop(listener);
        assert!(!answers(address));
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
    fn how_to_start_the_service_follows_the_client_language() {
        for message in [how_to_start, not_the_service] {
            let english = message(Some("en-US"));
            assert_eq!(message(None), english);
            assert_ne!(message(Some("ru-RU")), english);
        }
    }
}
