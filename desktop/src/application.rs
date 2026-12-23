// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The application: the server in this process, and the window on its loopback page.
//! It takes the server's command line.

use std::io::IsTerminal;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::ExitCode;
use std::sync::Mutex;

use anyhow::{Context, anyhow};
#[cfg(target_os = "macos")]
use tauri::menu::{HELP_SUBMENU_ID, Menu, MenuItem};
use tauri::{AppHandle, Manager, RunEvent, WebviewWindow};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tokio::sync::oneshot;
use torrplay::{Command, Config, EngineDidNotStart, LogFormat};

#[cfg(target_os = "macos")]
use crate::help;
use crate::opening::{self, Request};
use crate::window::{self, Notice, Pages};

/// Runs the server until `stop` fires, its sender is gone, or a termination signal
/// arrives. The application waits for this before it exits.
fn serve(
    config: &Config,
    format: LogFormat,
    app: &AppHandle,
    stop: oneshot::Receiver<()>,
) -> anyhow::Result<()> {
    let startup = torrplay::start_logging(config, format);
    let log = startup.log.clone();
    #[cfg(feature = "heap-profiling")]
    let profiler_stop = startup.profiler_stop();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the runtime")?;
    let opener = app.clone();
    let stopping = app.clone();
    let result = runtime.block_on(async {
        // Before the listener binds, as in the executable. Logging out sends these, and
        // the store must still record a clean shutdown.
        // A dropped sender means the application is ending too.
        let torrplay::StopRequests { shutdown, hurry } = torrplay::termination_or(async {
            let _ = stop.await;
        });
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let (force, forced) = tokio::sync::watch::channel(false);
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let mut force_player_wait = forced.clone();
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        let server_hurry = async move {
            let mut forced = forced;
            let _ = forced.wait_for(|forced| *forced).await;
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let server_hurry = hurry;
        let server = torrplay::run_server(
            config,
            startup,
            move |listening| {
                let shell = opener.state::<Shell>();
                shell.advance(Stage::Running);
                let opened = window::window_url(listening).and_then(|own| {
                    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                    if (listening.ip().is_loopback() || listening.ip().is_unspecified())
                        && let Err(error) = config.data_dir().and_then(|data_dir| {
                            crate::player_choice::NativePlayers::attach(
                                &opener,
                                own.clone(),
                                &data_dir,
                            )
                        })
                    {
                        tracing::warn!(%error, "standalone player choices are unavailable");
                    }
                    #[cfg(target_os = "macos")]
                    {
                        // Native Quit can wait for this server thread on the
                        // main thread. Queue the UI work and never wait for it.
                        let application = opener.clone();
                        opener.run_on_main_thread(move || {
                            if application.state::<Shell>().stage() != Stage::Stopping
                                && let Err(error) = window::open_window(&application, own)
                            {
                                window_failed(&application, error);
                            }
                        })?;
                        Ok(())
                    }
                    #[cfg(not(target_os = "macos"))]
                    window::open_window(&opener, own)
                });
                if let Err(error) = opened {
                    // Stops in order like any other way out, and is reported then.
                    window_failed(&opener, error);
                }
            },
            torrplay::StopRequests {
                shutdown: async {
                    shutdown.await;
                    #[cfg(feature = "heap-profiling")]
                    profiler_stop.cancel();
                    stopping.state::<Shell>().advance(Stage::Stopping);
                    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                    if let Some(players) =
                        stopping.try_state::<crate::player_choice::NativePlayers>()
                        && let Err(error) = players
                            .shutdown(async {
                                let _ = force_player_wait.wait_for(|forced| *forced).await;
                            })
                            .await
                    {
                        tracing::warn!(%error, "TorrPlayer did not shut down cleanly");
                    }
                },
                hurry: server_hurry,
            },
        );
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            // A second signal can arrive while a native launch is still
            // holding up the first stop request, before server drain starts.
            tokio::pin!(server);
            tokio::select! {
                result = &mut server => result,
                () = hurry => {
                    force.send_replace(true);
                    server.await
                }
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        server.await
    });
    runtime.shutdown_timeout(torrplay::RUNTIME_SHUTDOWN_MAX);
    log.flush();
    result
}

pub(crate) fn window_failed(app: &AppHandle, error: anyhow::Error) {
    let shell = app.state::<Shell>();
    shell.fail_window(error);
    shell.request_stop();
}

/// Runs `work`, with a panic as its error, so that the application hears of it and
/// does not stay running without its server.
fn catching_panic(work: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
    catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|panic| {
        let message = panic
            .downcast_ref::<&str>()
            .map(ToString::to_string)
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "no message".to_owned());
        Err(anyhow!("the server panicked: {message}"))
    })
}

/// How far the server has got, which says what a failure means.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Starting,
    Running,
    Stopping,
}

/// What to tell the user about `error` at `stage`, if anything: nobody is waiting on
/// an application they already closed, whose failure to stop is in the logs. The
/// listener opens before the engine starts, so running alone does not mean it worked.
fn failure_notice(stage: Stage, error: &anyhow::Error) -> Option<Notice> {
    match stage {
        Stage::Starting => Some(Notice::CouldNotStart),
        Stage::Running if error.downcast_ref::<EngineDidNotStart>().is_some() => {
            Some(Notice::CouldNotStart)
        }
        Stage::Running => Some(Notice::StoppedWorking),
        Stage::Stopping => None,
    }
}

#[cfg(target_os = "macos")]
const HELP_ITEM_ID: &str = "torrplay-offline-help";

#[cfg(target_os = "macos")]
fn macos_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::default(app)?;
    if help::macos_help_candidate().is_some()
        && let Some(entry) = menu.get(HELP_SUBMENU_ID)
        && let Some(submenu) = entry.as_submenu()
    {
        let (title, label) = help::help_labels(crate::window::locale().as_deref());
        submenu.set_text(title)?;
        submenu.append(&MenuItem::with_id(
            app,
            HELP_ITEM_ID,
            label,
            true,
            None::<&str>,
        )?)?;
    }
    Ok(menu)
}

#[cfg(target_os = "macos")]
pub(crate) fn refresh_help_menu(app: &AppHandle) {
    if let Some(menu) = app.menu()
        && let Some(entry) = menu.get(HELP_SUBMENU_ID)
        && let Some(submenu) = entry.as_submenu()
        && let Some(entry) = submenu.get(HELP_ITEM_ID)
        && let Some(item) = entry.as_menuitem()
    {
        let (title, label) = help::help_labels(window::locale().as_deref());
        let _ = submenu.set_text(title);
        let _ = item.set_text(label);
    }
}

#[cfg(target_os = "macos")]
fn help_location() -> Option<String> {
    let path = help::bundled_help()?;
    let (_, label) = help::help_labels(crate::window::locale().as_deref());
    Some(format!("{label}: {}", path.display()))
}

fn report_startup_error(error: impl std::fmt::Display, usage: bool) {
    eprintln!("torrplay-desktop: {error}");
    #[cfg(target_os = "macos")]
    if let Some(location) = help_location() {
        eprintln!("{location}");
    }
    if usage {
        eprintln!("\n{}", torrplay::USAGE);
    }
}

/// Logs why the application is ending and, with a `notice`, says so in a dialog, since
/// nothing shows standard error to someone who opened it from a menu. The window goes
/// first, since its server has gone and it would only show a blank page behind this.
fn report_failure(app: &AppHandle, error: &anyhow::Error, notice: Option<Notice>) {
    let message = format!("{error:#}");
    #[cfg(target_os = "macos")]
    let message = if notice == Some(Notice::CouldNotStart)
        && let Some(location) = help_location()
    {
        format!("{message}\n\n{location}")
    } else {
        message
    };
    tracing::error!(error = %message, "torrplay failed");
    eprintln!("torrplay-desktop: {message}");
    if let Some(notice) = notice {
        if let Some(window) = app.get_webview_window(window::MAIN_WINDOW)
            && let Err(error) = window.hide()
        {
            tracing::warn!(%error, "the window cannot be hidden");
        }
        app.dialog()
            .message(message)
            .title(window::notice_text(
                notice,
                crate::window::locale().as_deref(),
            ))
            .kind(MessageDialogKind::Error)
            .blocking_show();
    }
}

/// What the window, the server's thread, and a second launch share.
struct Shell {
    /// Stops the server, until the application asks to exit.
    stop: Mutex<Option<oneshot::Sender<()>>>,
    stage: Mutex<Stage>,
    /// What someone asked to open by launching the application again while it was
    /// stopping, once there was such a launch: a new run opens it.
    relaunch: Mutex<Option<Vec<Request>>>,
    /// This run's options, which a new run keeps.
    options: Vec<String>,
    /// Why the window could not open.
    window_failure: Mutex<Option<anyhow::Error>>,
}

impl Shell {
    fn new(stop: oneshot::Sender<()>, options: Vec<String>) -> Self {
        Self {
            stop: Mutex::new(Some(stop)),
            stage: Mutex::new(Stage::Starting),
            relaunch: Mutex::new(None),
            options,
            window_failure: Mutex::new(None),
        }
    }

    /// Stops the server, if that has not been asked already.
    fn request_stop(&self) {
        self.advance(Stage::Stopping);
        if let Some(stop) = self.stop.lock().ok().and_then(|mut stop| stop.take()) {
            let _ = stop.send(());
        }
    }

    fn fail_window(&self, error: anyhow::Error) {
        if let Ok(mut failure) = self.window_failure.lock() {
            *failure = Some(error);
        }
    }

    fn take_window_failure(&self) -> Option<anyhow::Error> {
        self.window_failure.lock().ok()?.take()
    }

    fn stage(&self) -> Stage {
        self.stage.lock().map_or(Stage::Stopping, |stage| *stage)
    }

    /// Moves on to `stage`, never back.
    fn advance(&self, stage: Stage) {
        if let Ok(mut current) = self.stage.lock() {
            *current = stage.max(*current);
        }
    }

    /// Route launches to the next run as soon as the window starts closing.
    /// The server stays up until the page has submitted its final playback sample.
    fn second_launch(
        &self,
        window: Option<WebviewWindow>,
        closing: bool,
        requests: Vec<Request>,
    ) -> Vec<Request> {
        if closing || self.stage() == Stage::Stopping {
            if let Ok(mut relaunch) = self.relaunch.lock() {
                relaunch.get_or_insert_default().extend(requests);
            }
            return Vec::new();
        }
        if let Some(window) = window {
            window::bring_forward(&window);
        }
        requests
    }

    /// The command line of a new run, if a launch asked for one.
    fn relaunch_arguments(&self) -> Option<Vec<std::ffi::OsString>> {
        let requests = self.relaunch.lock().ok()?.take()?;
        let program = std::env::args_os().next().unwrap_or_default();
        Some(opening::relaunch_arguments(
            program,
            &self.options,
            &requests,
        ))
    }
}

#[cfg(any(target_os = "macos", test))]
fn read_startup_settings(
    directory: &std::path::Path,
) -> std::io::Result<torrplay_settings_file::SettingsFile> {
    use std::io::{ErrorKind, Write};
    use torrplay_settings_file::{FILE_NAME, SettingsFile};

    const TEMPLATE: &str = include_str!("../../packaging/macos/torrplay.env");

    let path = directory.join(FILE_NAME);
    if let Some(settings) = SettingsFile::read(&path)? {
        return Ok(settings);
    }

    let create_template = || -> std::io::Result<()> {
        std::fs::create_dir_all(directory)?;
        let mut template = tempfile::NamedTempFile::new_in(directory)?;
        template.write_all(TEMPLATE.as_bytes())?;
        match template.persist_noclobber(&path) {
            Ok(_) => Ok(()),
            Err(error) if error.error.kind() == ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error.error),
        }
    };
    if let Err(error) = create_template() {
        let _ = writeln!(
            std::io::stderr(),
            "torrplay-desktop: could not create {}: {error}",
            path.display()
        );
    }
    Ok(SettingsFile::read(&path)?.unwrap_or_default())
}

#[cfg(any(windows, target_os = "macos", test))]
fn with_startup_settings(
    mut config: Config,
    settings: &torrplay_settings_file::SettingsFile,
) -> anyhow::Result<Config> {
    if let Some(value) = settings.get(torrplay::ALLOWED_HOSTS_VARIABLE) {
        config.add_allowed_hosts(value)?;
    }
    if config.listen.is_none()
        && let Some(value) = settings.get(torrplay::LISTEN_VARIABLE)
    {
        config.set_listen_from_variable(value.to_owned())?;
    }
    config.apply_download_dir_variable(
        settings
            .get(torrplay::DOWNLOAD_DIR_VARIABLE)
            .map(Into::into),
    )?;
    if let Some(value) = settings.get(torrplay::LOG_FORMAT_VARIABLE) {
        config.log_format = Some(torrplay::log_format(
            config.log_format,
            Some(value.to_owned()),
            false,
        )?);
    }
    Ok(config)
}

/// The application's entry point.
pub fn main() -> ExitCode {
    #[cfg(feature = "heap-profiling")]
    let profiler = {
        let settings = torrplay::ProfilerSettings::from_environment();
        settings.enable_startup_sampling();
        settings
    };
    let listen_variable = std::env::var_os(torrplay::LISTEN_VARIABLE)
        .map(|value| value.to_string_lossy().into_owned());
    let directory = std::env::current_dir().unwrap_or_default();
    let (options, requests) = opening::split_arguments(
        std::env::args().skip(1),
        &directory,
        &opening::options_with_values(torrplay::USAGE),
    );
    let mut config = match torrplay::parse_args(options.clone(), listen_variable) {
        Ok(Command::Run(config)) => config,
        Ok(Command::Help) => {
            println!(
                "torrplay-desktop takes the options of `torrplay [OPTIONS]` below. The other \
                 commands are only in the `torrplay` executable. A torrent file or magnet \
                 URI among the arguments opens on the add page, in the running \
                 application if there is one.\n"
            );
            print!("{}", torrplay::USAGE);
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            println!("\nDesktop option:\n{}", crate::help_viewer::USAGE_OPTION);
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            println!("torrplay-desktop {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(_) => {
            eprintln!("torrplay-desktop: only the `torrplay` executable has this command");
            return ExitCode::from(2);
        }
        Err(error) => {
            report_startup_error(error, true);
            return ExitCode::from(2);
        }
    };
    #[cfg(feature = "heap-profiling")]
    {
        config.profiler = profiler;
    }
    if let Some(value) = std::env::var_os(torrplay::ALLOWED_HOSTS_VARIABLE)
        && let Err(error) = config.add_allowed_hosts(&value.to_string_lossy())
    {
        report_startup_error(error, true);
        return ExitCode::from(2);
    }
    let download_dir_variable = std::env::var_os(torrplay::DOWNLOAD_DIR_VARIABLE);
    if let Err(error) = config.apply_download_dir_variable(download_dir_variable) {
        report_startup_error(format_args!("{error:#}"), true);
        return ExitCode::from(2);
    }
    if let Some(value) = std::env::var_os(torrplay::LOG_FORMAT_VARIABLE) {
        match torrplay::log_format(
            config.log_format,
            Some(value.to_string_lossy().into_owned()),
            false,
        ) {
            Ok(format) => config.log_format = Some(format),
            Err(error) => {
                report_startup_error(error, true);
                return ExitCode::from(2);
            }
        }
    }
    match run(config, options, requests) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            report_startup_error(format_args!("{error:#}"), false);
            ExitCode::FAILURE
        }
    }
}

fn run(config: Config, options: Vec<String>, requests: Vec<Request>) -> anyhow::Result<()> {
    let (stop, stopped) = oneshot::channel();
    #[cfg(target_os = "macos")]
    let (server_finished, server_done) = std::sync::mpsc::channel();
    let app = tauri::Builder::default()
        // First, so a second launch ends before the rest of it starts anything.
        .plugin(tauri_plugin_single_instance::init(
            |app, arguments, directory| {
                let (_, requests) = opening::split_arguments(
                    arguments.into_iter().skip(1),
                    std::path::Path::new(&directory),
                    &opening::options_with_values(torrplay::USAGE),
                );
                #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                let closing = app
                    .try_state::<crate::player_choice::NativePlayers>()
                    .is_some_and(|players| players.closing_window());
                #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
                let closing = false;
                let now = app.state::<Shell>().second_launch(
                    app.get_webview_window(window::MAIN_WINDOW),
                    closing,
                    requests,
                );
                for request in now {
                    window::open_request(app, request);
                }
            },
        ))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(Shell::new(stop, options))
        .manage(Pages::default());
    #[cfg(target_os = "linux")]
    let app = app.plugin(tauri_plugin_shell::init());
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    let app = app.invoke_handler(tauri::generate_handler![
        crate::client_language::set_client_language,
        crate::player_choice::player_choice,
        opening::pick_torrent_file
    ]);
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let app = app.invoke_handler(tauri::generate_handler![
        crate::client_language::set_client_language,
        opening::pick_torrent_file
    ]);
    #[cfg(target_os = "macos")]
    let app = app.menu(macos_menu).on_menu_event(|app, event| {
        if event.id() == HELP_ITEM_ID {
            help::open_help(app);
        }
    });
    let app = app
        .setup(move |app| {
            let handle = app.handle().clone();
            #[cfg(target_os = "linux")]
            crate::linux_title_bar::set_desktop_id(&handle.config().identifier);
            crate::client_language::restore(&handle);
            for request in requests {
                window::open_request(&handle, request);
            }
            // The window opens from here once the server listens.
            std::thread::spawn(move || {
                let result = catching_panic(|| {
                    #[cfg(any(windows, target_os = "macos"))]
                    let config = {
                        let directory = handle.path().app_config_dir()?;
                        let path = directory.join(torrplay_settings_file::FILE_NAME);
                        let load = || {
                            #[cfg(target_os = "macos")]
                            let settings = read_startup_settings(&directory)?;
                            #[cfg(windows)]
                            let settings = torrplay_settings_file::SettingsFile::read(&path)?
                                .unwrap_or_default();
                            with_startup_settings(config, &settings)
                        };
                        load().with_context(|| format!("loading {}", path.display()))?
                    };
                    let format = torrplay::log_format(
                        config.log_format,
                        None,
                        std::io::stderr().is_terminal(),
                    )?;
                    serve(&config, format, &handle, stopped)
                });
                #[cfg(target_os = "macos")]
                let _ = server_finished.send(());
                let shell = handle.state::<Shell>();
                let code = if let Some(error) = shell.take_window_failure() {
                    report_failure(&handle, &error, Some(Notice::CouldNotStart));
                    1
                } else if let Err(error) = result {
                    report_failure(&handle, &error, failure_notice(shell.stage(), &error));
                    let code = 1;
                    #[cfg(target_os = "macos")]
                    let code = if error.is::<torrplay::ArgsError>() {
                        2
                    } else {
                        code
                    };
                    code
                } else {
                    0
                };
                // A new run, if a launch asked for one, starts once this has exited.
                handle.exit(code);
            });
            Ok(())
        })
        .build(crate::context())
        .context("starting the application")?;
    app.run(move |app, event| match event {
        RunEvent::ExitRequested {
            code: None, api, ..
        } => {
            // The last window closed: the server shuts down in order first, and
            // ends the application with a code when it has.
            api.prevent_exit();
            app.state::<Shell>().request_stop();
        }
        // The new run starts here, once the single instance's lock is let go, which Tauri
        // does only on cleaning up after this event.
        RunEvent::Exit => {
            crate::client_language::finish(app);
            #[cfg(target_os = "macos")]
            {
                // AppKit's applicationWillTerminate can reach this event
                // directly for Quit from the menu or Dock. The player and
                // server stop on the server thread, before its UI cleanup.
                app.state::<Shell>().request_stop();
                // Allow the full server drain after the native handoff or
                // progress save settles, then let the server runtime stop.
                let wait = std::time::Duration::from_secs(15)
                    + torrplay::SHUTDOWN_TIMEOUT_DEFAULT
                    + torrplay::RUNTIME_SHUTDOWN_MAX;
                if server_done.recv_timeout(wait).is_err() {
                    tracing::warn!("macOS quit could not wait for server shutdown");
                }
                if let Some(players) = app.try_state::<crate::player_choice::NativePlayers>() {
                    players.withdraw_installed_playlist_on_exit();
                }
            }
            if let Some(arguments) = app.state::<Shell>().relaunch_arguments() {
                app.cleanup_before_exit();
                let mut env = tauri::Env::default();
                env.args_os = arguments;
                tauri::process::restart(&env);
            }
        }
        // How macOS asks an application to open something, rather than a command line.
        #[cfg(target_os = "macos")]
        RunEvent::Opened { urls } => {
            for request in urls.iter().filter_map(opening::request_of_url) {
                window::open_request(app, request);
            }
        }
        _ => {}
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_settings_create_a_template_and_preserve_edits() -> anyhow::Result<()> {
        use torrplay_settings_file::{FILE_NAME, SettingsFile};

        let home = tempfile::tempdir()?;
        let directory = home.path().join("Application Support/org.torrplay.desktop");
        let path = directory.join(FILE_NAME);

        assert_eq!(read_startup_settings(&directory)?, SettingsFile::default());
        let created = std::fs::read_to_string(&path)?;
        for key in [
            torrplay::ALLOWED_HOSTS_VARIABLE,
            torrplay::LISTEN_VARIABLE,
            torrplay::DOWNLOAD_DIR_VARIABLE,
            torrplay::LOG_FORMAT_VARIABLE,
        ] {
            assert!(created.contains(&format!("#{key}=")), "{key}");
        }

        let edited = "# My network\nTORRPLAY_ALLOWED_HOSTS=torrplay,*.home.arpa\n\
                      TORRPLAY_LISTEN=127.0.0.1:8643\nTORRPLAY_LOG_FORMAT=text\n\
                      TORRPLAY_DOWNLOAD_DIR=\"/Volumes/Media/TorrPlay Downloads\"\n";
        std::fs::write(&path, edited)?;
        let settings = read_startup_settings(&directory)?;
        let config = with_startup_settings(Config::default(), &settings)?;
        assert_eq!(config.allowed_hosts, ["torrplay", "*.home.arpa"]);
        assert_eq!(config.listen, Some("127.0.0.1:8643".parse()?));
        assert_eq!(config.log_format, Some(LogFormat::Text));
        assert_eq!(
            config.download_dir(&directory),
            std::path::Path::new("/Volumes/Media/TorrPlay Downloads")
        );

        let address = "127.0.0.1:8644".parse()?;
        let overrides = Config {
            allowed_hosts: vec!["nas.lan".into()],
            listen: Some(address),
            download_dir: Some("/Volumes/Other/Downloads".into()),
            log_format: Some(LogFormat::Json),
            ..Config::default()
        };
        let config = with_startup_settings(overrides, &settings)?;
        assert_eq!(config.allowed_hosts, ["nas.lan", "torrplay", "*.home.arpa"]);
        assert_eq!(config.listen, Some(address));
        assert_eq!(config.log_format, Some(LogFormat::Json));
        assert_eq!(
            config.download_dir(&directory),
            std::path::Path::new("/Volumes/Other/Downloads")
        );
        assert_eq!(std::fs::read_to_string(&path)?, edited);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn missing_startup_settings_are_optional_when_template_creation_fails() -> anyhow::Result<()> {
        use torrplay_settings_file::SettingsFile;

        let home = tempfile::tempdir()?;
        let directory = home.path().join("settings");
        std::os::unix::fs::symlink(home.path().join("missing"), &directory)?;
        assert_eq!(read_startup_settings(&directory)?, SettingsFile::default());
        Ok(())
    }

    #[test]
    fn a_failure_says_what_it_means_at_each_stage() {
        let other = || anyhow!("invented");
        let engine = || other().context(EngineDidNotStart);
        assert_eq!(
            failure_notice(Stage::Starting, &other()),
            Some(Notice::CouldNotStart)
        );
        assert_eq!(
            failure_notice(Stage::Running, &other()),
            Some(Notice::StoppedWorking)
        );
        assert_eq!(
            failure_notice(Stage::Running, &engine()),
            Some(Notice::CouldNotStart)
        );
        assert_eq!(failure_notice(Stage::Stopping, &other()), None);
        assert_eq!(failure_notice(Stage::Stopping, &engine()), None);
    }

    #[test]
    fn asking_to_stop_twice_stops_once() {
        let (stop, mut stopped) = oneshot::channel();
        let shell = Shell::new(stop, Vec::new());
        shell.request_stop();
        shell.request_stop();
        assert_eq!(shell.stage(), Stage::Stopping);
        assert_eq!(stopped.try_recv(), Ok(()));
    }

    #[test]
    fn a_stage_never_goes_back() {
        let (stop, _stopped) = oneshot::channel();
        let shell = Shell::new(stop, Vec::new());
        shell.advance(Stage::Stopping);
        shell.advance(Stage::Running);
        assert_eq!(shell.stage(), Stage::Stopping);
    }

    #[test]
    fn launches_during_the_final_save_wait_for_the_next_run_without_stopping_the_server() {
        for requests in [vec![], vec![Request::Magnet("magnet:?invented".into())]] {
            let (stop, mut stopped) = oneshot::channel();
            let shell = Shell::new(stop, vec![]);
            shell.advance(Stage::Running);
            assert!(shell.second_launch(None, true, requests.clone()).is_empty());
            assert_eq!(shell.stage(), Stage::Running);
            assert_eq!(stopped.try_recv(), Err(oneshot::error::TryRecvError::Empty));
            shell.request_stop();
            let arguments = shell.relaunch_arguments().expect("a new run was requested");
            let expected = if requests.is_empty() {
                vec![]
            } else {
                vec![std::ffi::OsString::from("magnet:?invented")]
            };
            assert_eq!(&arguments[1..], expected);
        }
    }

    #[test]
    fn a_second_launch_routes_by_server_stage_when_the_window_is_not_closing() {
        let (stop, _stopped) = oneshot::channel();
        let shell = Shell::new(stop, vec!["--no-dht".to_owned()]);
        let request = || vec![Request::Magnet("magnet:?invented".to_owned())];
        assert_eq!(
            shell.second_launch(None, false, request()),
            request(),
            "opened now"
        );
        assert!(shell.relaunch_arguments().is_none(), "the window is coming");
        shell.advance(Stage::Stopping);
        assert!(
            shell.second_launch(None, false, request()).is_empty(),
            "kept for the new run"
        );
        let arguments = shell.relaunch_arguments().unwrap_or_default();
        assert_eq!(
            &arguments[1..],
            ["--no-dht", "magnet:?invented"].map(std::ffi::OsString::from)
        );
        assert!(shell.relaunch_arguments().is_none(), "taken once");
    }

    #[test]
    fn a_panic_becomes_an_error() {
        let error = catching_panic(|| panic!("invented")).map_err(|error| error.to_string());
        assert_eq!(error, Err("the server panicked: invented".to_owned()));
        assert!(catching_panic(|| Ok(())).is_ok());
    }
}
