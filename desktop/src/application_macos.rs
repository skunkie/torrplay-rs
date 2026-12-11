// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The macOS application starts its embedded server only for a local launch.

use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{RunEvent, Url};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use super::{
    AppHandle, Config, Context, ExitCode, HELP_ITEM_ID, IsTerminal, Manager, Mutex, Pages, Request,
    Shell, catching_panic, failure_notice, help, local_config, log_failure, macos_menu_base,
    oneshot, opening, read_startup_settings, report_startup_error, serve, window, window_failed,
    with_startup_settings,
};
use crate::player_choice::NativePlayers;
use crate::remote::{self, Failure, Target};

#[path = "application_macos/instance.rs"]
mod instance;

// JSON may escape each payload byte as six ASCII bytes.
const MAX_RETAINED_BYTES: u64 = 8 * opening::launches::MAX_BYTES as u64;

const RESTORE: &str = "--restore-desktop-launches";
const RETAINED_PREFIX: &str = "relaunch-";
const RETAINED_RANDOM_BYTES: usize = 16;

enum Launch {
    Local(Vec<String>, Vec<Request>),
    Remote(Result<Target, Failure>),
}

#[derive(Deserialize, Serialize)]
enum QueuedLaunch {
    Arguments(Vec<String>),
    RemoteError(Failure),
}

enum Startup {
    Single(Launch, Option<Config>),
    Restore(String),
}

struct RetainedLaunches {
    path: PathBuf,
    launches: Vec<Launch>,
}

impl RetainedLaunches {
    fn write(directory: &Path, launches: &[QueuedLaunch]) -> anyhow::Result<String> {
        anyhow::ensure!(launches.len() <= opening::launches::MAX_COUNT);
        let mut file = tempfile::Builder::new()
            .prefix(RETAINED_PREFIX)
            .rand_bytes(RETAINED_RANDOM_BYTES)
            .tempfile_in(directory)?;
        {
            let mut writer = BufWriter::new(file.as_file_mut());
            serde_json::to_writer(&mut writer, launches)?;
            writer.flush()?;
        }
        anyhow::ensure!(file.as_file().metadata()?.len() <= MAX_RETAINED_BYTES);
        file.as_file().sync_all()?;
        let name = file
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .context("locating the retained desktop launches")?
            .to_owned();
        file.keep()?;
        Ok(name)
    }

    fn read(directory: &Path, name: &str, launch_directory: &Path) -> anyhow::Result<Self> {
        anyhow::ensure!(
            name.strip_prefix(RETAINED_PREFIX).is_some_and(|suffix| {
                suffix.len() == RETAINED_RANDOM_BYTES
                    && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
            }),
            "invalid desktop launch batch reference"
        );
        let path = directory.join(name);
        let metadata = path.symlink_metadata()?;
        anyhow::ensure!(
            metadata.is_file()
                && metadata.uid() == rustix::process::getuid().as_raw()
                && metadata.mode() & 0o077 == 0,
            "the retained desktop launches are not private"
        );
        anyhow::ensure!(metadata.len() <= MAX_RETAINED_BYTES);
        let queued: Vec<QueuedLaunch> = serde_json::from_reader(BufReader::new(
            File::open(&path)?.take(MAX_RETAINED_BYTES + 1),
        ))?;
        anyhow::ensure!(queued.len() <= opening::launches::MAX_COUNT);
        let mut budget = opening::launches::Budget::default();
        let launches = queued
            .into_iter()
            .map(|launch| match launch {
                QueuedLaunch::Arguments(arguments) => Launch::parse(arguments, launch_directory),
                QueuedLaunch::RemoteError(failure) => Launch::Remote(Err(failure)),
            })
            .map(|launch| {
                anyhow::ensure!(
                    budget.admit(launch.bytes()),
                    "retained launches exceed the queue limit"
                );
                Ok(launch)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(Self { path, launches })
    }

    fn remove(path: PathBuf) {
        if let Err(error) = fs::remove_file(path) {
            tracing::warn!(kind = ?error.kind(), "could not remove the retained desktop launches");
        }
    }
}

impl Launch {
    fn parse(arguments: Vec<String>, directory: &Path) -> Self {
        let mut values = opening::options_with_values(torrplay::USAGE);
        values.push("--server");
        let (mut options, requests) = opening::split_arguments(arguments, directory, &values);
        match remote::parse(&options, !requests.is_empty()) {
            Some(remote) => Self::Remote(remote),
            None => {
                resolve_local_paths(&mut options, directory, &values);
                Self::Local(options, requests)
            }
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Remote(target) => remote::launch_bytes(target),
            Self::Local(options, requests) => {
                opening::launches::request_bytes(requests)
                    + options.iter().map(|s| 32 + s.len()).sum::<usize>()
            }
        }
    }

    fn serialize(self) -> QueuedLaunch {
        match self {
            Self::Remote(Ok(target)) => QueuedLaunch::Arguments(target.arguments()),
            Self::Remote(Err(failure)) => QueuedLaunch::RemoteError(failure),
            Self::Local(options, requests) => QueuedLaunch::Arguments(
                opening::relaunch_arguments(Default::default(), &options, &requests)
                    .into_iter()
                    .skip(1)
                    .map(|argument| argument.to_string_lossy().into_owned())
                    .collect(),
            ),
        }
    }
}

fn resolve_local_paths(options: &mut [String], directory: &Path, with_values: &[&str]) {
    let path_option = |name: &str| matches!(name, "--data-dir" | "--download-dir");
    let absolute = |value: &str| {
        let path = Path::new(value);
        (!value.is_empty() && path.is_relative()).then(|| directory.join(path))
    };
    let mut options = options.iter_mut();
    while let Some(option) = options.next() {
        if let Some((name, value)) = option.split_once('=') {
            if path_option(name)
                && let Some(path) = absolute(value)
            {
                *option = format!("{name}={}", path.to_string_lossy());
            }
        } else if with_values.contains(&option.as_str()) {
            // Other options can also consume the next argument. Do not treat
            // one of their values as a path option.
            let resolve = path_option(option);
            if let Some(value) = options.next()
                && resolve
                && let Some(path) = absolute(value)
            {
                *value = path.to_string_lossy().into_owned();
            }
        }
    }
}

#[derive(Default)]
struct Local {
    done: Option<mpsc::Receiver<()>>,
    origin: Option<Url>,
    reporting_failure: bool,
    quit: Quit,
    queued: Vec<Launch>,
    budget: opening::launches::Budget,
    admission_closed: bool,
}

#[derive(Default)]
enum Quit {
    #[default]
    Running,
    DrainingRemote(Option<i32>),
    StoppingLocal(Option<i32>),
}

impl Local {
    fn enqueue(&mut self, launches: impl IntoIterator<Item = Launch>) -> bool {
        if self.admission_closed {
            return false;
        }
        let mut budget = self.budget;
        let before = self.queued.len();
        for launch in launches {
            if !budget.admit(launch.bytes()) {
                self.queued.truncate(before);
                return false;
            }
            self.queued.push(launch);
        }
        self.budget = budget;
        true
    }

    fn finish_launches(&mut self) -> Vec<Launch> {
        self.admission_closed = true;
        self.take_launches()
    }

    fn take_launches(&mut self) -> Vec<Launch> {
        self.budget = Default::default();
        std::mem::take(&mut self.queued)
    }
}

fn restore_reference(arguments: &[String]) -> Option<&str> {
    match arguments {
        [flag, reference] if flag == RESTORE => Some(reference),
        _ => None,
    }
}

fn startup(arguments: Vec<String>, directory: &Path) -> Result<Startup, ExitCode> {
    if let Some(reference) = restore_reference(&arguments) {
        // Only the active instance reads the file. Another process may have
        // claimed ownership between the exiting app and its replacement.
        return Ok(Startup::Restore(reference.to_owned()));
    }
    let mut launch = Launch::parse(arguments, directory);
    let initial_config = match &mut launch {
        Launch::Local(options, _) => Some(local_config(std::mem::take(options))?),
        Launch::Remote(_) => None,
    };
    Ok(Startup::Single(launch, initial_config))
}

pub(super) fn main() -> ExitCode {
    let directory = std::env::current_dir().unwrap_or_default();
    let arguments = std::env::args().skip(1).collect();
    let startup = match startup(arguments, &directory) {
        Ok(startup) => startup,
        Err(code) => return code,
    };
    match run(startup) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            report_startup_error(format_args!("{error:#}"), false);
            ExitCode::FAILURE
        }
    }
}

pub(super) fn remember_origin(app: &AppHandle, origin: Url) {
    if let Ok(mut local) = app.state::<Mutex<Local>>().lock() {
        local.origin = Some(origin);
    }
}

pub(crate) fn exit_after_remote_failure(app: &AppHandle) {
    if app.windows().is_empty()
        && app
            .state::<Mutex<Local>>()
            .lock()
            .is_ok_and(|local| local.done.is_none() && !local.reporting_failure)
    {
        app.exit(1);
    }
}

pub(crate) fn defer_remote_launch(
    app: &AppHandle,
    requested: Result<Target, Failure>,
) -> Option<Result<Target, Failure>> {
    let state = app.state::<Mutex<Local>>();
    let mut local = state.lock().ok()?;
    if matches!(local.quit, Quit::Running) {
        return Some(requested);
    }
    if !local.enqueue([Launch::Remote(requested)]) {
        tracing::warn!("desktop launch queue is full or closed");
    }
    None
}

// The listener only acknowledges launches accepted into this queue. Native
// Quit closes admission under the same lock as its final queue snapshot.
fn submit(app: &AppHandle, launches: Vec<Launch>) -> bool {
    let schedule = {
        let state = app.state::<Mutex<Local>>();
        let Ok(mut local) = state.lock() else {
            return false;
        };
        if !local.enqueue(launches) {
            return false;
        }
        matches!(local.quit, Quit::Running)
    };
    if schedule {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let launches = handle
                .state::<Mutex<Local>>()
                .lock()
                .ok()
                .and_then(|mut local| {
                    matches!(local.quit, Quit::Running).then(|| local.take_launches())
                });
            for launch in launches.into_iter().flatten() {
                dispatch(&handle, launch, None);
            }
        });
    }
    true
}

fn single_instance() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    tauri::plugin::Builder::new("desktop-instance")
        .setup(|app, _| {
            let request = instance::Request {
                arguments: std::env::args_os()
                    .skip(1)
                    .map(|argument| argument.to_string_lossy().into_owned())
                    .collect(),
                directory: std::env::current_dir()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            };
            let Some(mut instance) = instance::Instance::open(&app.config().identifier, &request)?
            else {
                app.cleanup_before_exit();
                std::process::exit(0);
            };
            let handle = app.clone();
            instance.listen(move |request| {
                let directory = Path::new(&request.directory);
                if let Some(reference) = restore_reference(&request.arguments) {
                    let batch = instance::private_directory()
                        .map_err(anyhow::Error::from)
                        .and_then(|private| RetainedLaunches::read(&private, reference, directory));
                    let Ok(RetainedLaunches { path, launches }) = batch else {
                        tracing::warn!("could not read the retained desktop launches");
                        return false;
                    };
                    if submit(&handle, launches) {
                        RetainedLaunches::remove(path);
                        return true;
                    }
                    return false;
                }
                submit(&handle, vec![Launch::parse(request.arguments, directory)])
            })?;
            app.resources_table().add(instance);
            Ok(())
        })
        .build()
}

fn dispatch(app: &AppHandle, launch: Launch, config: Option<Config>) -> bool {
    let state = app.state::<Mutex<Local>>();
    if let Ok(mut local) = state.lock()
        && !matches!(local.quit, Quit::Running)
    {
        return local.enqueue([launch]);
    }
    match launch {
        // This is already on the main thread. Leaving another callback
        // queued here would let Quit miss a launch removed from our queue.
        Launch::Remote(target) => remote::launch_on_main_thread(app, target),
        Launch::Local(options, requests) => {
            if let Some(window) = app.get_webview_window(window::MAIN_WINDOW) {
                for request in requests {
                    window::open_request(app, request);
                }
                if !remote::focus_macos_owned_form(app, window.label()) {
                    window::bring_forward(&window);
                }
                return true;
            }
            let Ok(mut local) = state.lock() else {
                return false;
            };
            if let Some(url) = local.origin.clone() {
                drop(local);
                for request in requests {
                    window::open_request(app, request);
                }
                if let Err(error) = window::open_window(app, url) {
                    window_failed(app, error);
                }
                return true;
            }
            if local.done.is_some() || local.reporting_failure {
                drop(local);
                for request in requests {
                    window::open_request(app, request);
                }
                return true;
            }
            let config = match config.map_or_else(|| local_config(options), Ok) {
                Ok(config) => config,
                Err(_) => return false,
            };
            let (stop, receiver) = oneshot::channel();
            if !app.state::<Shell>().prepare_start(stop) {
                return false;
            }
            let (finished, done) = mpsc::channel();
            local.done = Some(done);
            drop(local);
            for request in requests {
                window::open_request(app, request);
            }
            let handle = app.clone();
            std::thread::spawn(move || run_server(handle, config, receiver, finished));
        }
    }
    true
}

fn dispatch_initial(
    launches: Vec<Launch>,
    mut config: Option<Config>,
    mut dispatch: impl FnMut(Launch, Option<Config>) -> bool,
) -> bool {
    let mut accepted = false;
    for launch in launches {
        accepted |= dispatch(launch, config.take());
    }
    accepted
}

fn run_server(
    app: AppHandle,
    config: Config,
    receiver: oneshot::Receiver<()>,
    done: mpsc::Sender<()>,
) {
    let result = catching_panic(|| {
        let directory = app.path().app_config_dir()?;
        let path = directory.join(torrplay_settings_file::FILE_NAME);
        let settings = read_startup_settings(&directory)
            .with_context(|| format!("loading {}", path.display()))?;
        let config = with_startup_settings(config, &settings)
            .with_context(|| format!("applying {}", path.display()))?;
        let format =
            torrplay::log_format(config.log_format, None, std::io::stderr().is_terminal())?;
        serve(&config, format, &app, receiver)
    });
    let _ = done.send(());
    let shell = app.state::<Shell>();
    let window_error = shell.take_window_failure();
    let stage = shell.stage();
    let (code, failure) = if let Some(error) = window_error {
        let notice = Some(super::Notice::CouldNotStart);
        let message = log_failure(&error, notice);
        (1, notice.map(|notice| (notice, message)))
    } else if let Err(error) = result {
        let notice = failure_notice(stage, &error);
        let message = log_failure(&error, notice);
        let code = if error.is::<torrplay::ArgsError>() {
            2
        } else {
            1
        };
        (code, notice.map(|notice| (notice, message)))
    } else {
        (0, None)
    };
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || finish_local(&handle, code, failure));
}

fn finish_local(app: &AppHandle, code: i32, failure: Option<(super::Notice, String)>) {
    {
        let state = app.state::<Mutex<Local>>();
        let Ok(mut local) = state.lock() else { return };
        match &mut local.quit {
            Quit::DrainingRemote(exit_code) => {
                exit_code.get_or_insert(code);
                local.done = None;
                return;
            }
            Quit::StoppingLocal(exit_code) => {
                let code = exit_code.unwrap_or(code);
                local.done = None;
                drop(local);
                app.exit(code);
                return;
            }
            Quit::Running => {}
        }
        local.origin = None;
        local.done = None;
        local.reporting_failure = failure.is_some();
    }
    if let Some(players) = NativePlayers::current(app) {
        players.withdraw_installed_playlist_on_exit();
    }
    NativePlayers::clear(app);
    if let Some(window) = app.get_webview_window(window::MAIN_WINDOW) {
        let _ = window.destroy();
    }
    let Some((notice, message)) = failure else {
        if app.get_window(remote::LABEL).is_none() {
            app.exit(code);
        }
        return;
    };
    let offer_connect = notice == super::Notice::CouldNotStart;
    let locale = window::locale();
    let dialog = app
        .dialog()
        .message(message)
        .title(window::notice_text(notice, locale.as_deref()))
        .kind(MessageDialogKind::Error);
    let dialog = if offer_connect {
        dialog.buttons(MessageDialogButtons::OkCancelCustom(
            remote::connect_label().into(),
            remote::language("Close", "Закрыть").into(),
        ))
    } else {
        dialog
    };
    let handle = app.clone();
    dialog.show(move |connect| {
        let app = handle.clone();
        let _ = handle.run_on_main_thread(move || {
            let state = app.state::<Mutex<Local>>();
            let Ok(mut local) = state.lock() else { return };
            local.reporting_failure = false;
            if !matches!(local.quit, Quit::Running) {
                return;
            }
            let running = local.done.is_some();
            drop(local);
            if offer_connect && connect {
                remote::show_connect(&app);
            } else if !running && app.windows().is_empty() {
                app.exit(code);
            }
        });
    });
}

fn continue_quit(app: &AppHandle, exit: impl FnOnce(i32), wait_for_server: impl FnOnce()) {
    let (exit_code, local_running) = {
        let state = app.state::<Mutex<Local>>();
        let Some(mut local) = state.lock().ok() else {
            exit(1);
            return;
        };
        let Quit::DrainingRemote(exit_code) = local.quit else {
            return;
        };
        local.quit = Quit::StoppingLocal(exit_code);
        (exit_code, local.done.is_some())
    };
    if local_running {
        wait_for_server();
        app.state::<Shell>().request_stop();
    } else {
        exit(exit_code.unwrap_or_default());
    }
}

fn run(startup: Startup) -> anyhow::Result<()> {
    let (stop, _) = oneshot::channel();
    let app = tauri::Builder::default()
        .plugin(single_instance())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(Shell::new(stop, Vec::new()))
        .manage(Mutex::new(Local::default()))
        .manage(Pages::default())
        .manage(remote::WindowTarget::default())
        .invoke_handler(tauri::generate_handler![
            crate::client_language::set_client_language,
            crate::player_choice::player_choice,
            opening::pick_torrent_file
        ])
        .menu(|app| {
            crate::client_language::restore(app);
            let menu = macos_menu_base(app)?;
            remote::install_app_menu(app, &menu)?;
            Ok(menu)
        })
        .on_menu_event(|app, event| {
            if event.id() == HELP_ITEM_ID {
                help::open_help(app);
            } else if app
                .state::<Mutex<Local>>()
                .lock()
                .is_ok_and(|local| matches!(local.quit, Quit::Running))
            {
                remote::menu_action(app, event.id().as_ref());
            }
        })
        .on_window_event(|window, event| {
            if window.label() == crate::window::MAIN_WINDOW
                && matches!(event, tauri::WindowEvent::Focused(true))
            {
                remote::macos_connection_menu(window.app_handle(), false);
            }
        })
        .setup(move |app| {
            let (launches, config, retained) = match startup {
                Startup::Single(launch, config) => (vec![launch], config, None),
                Startup::Restore(reference) => {
                    let batch = RetainedLaunches::read(
                        &instance::private_directory()?,
                        &reference,
                        &std::env::current_dir().unwrap_or_default(),
                    )?;
                    (batch.launches, None, Some(batch.path))
                }
            };
            let accepted = dispatch_initial(launches, config, |launch, config| {
                dispatch(app.handle(), launch, config)
            });
            if let Some(path) = retained {
                RetainedLaunches::remove(path);
            }
            if !accepted {
                app.handle().exit(2);
            }
            Ok(())
        })
        .build(crate::context())
        .context("starting the application")?;
    app.run(move |app, event| match event {
        RunEvent::ExitRequested { code, api, .. } => {
            {
                let state = app.state::<Mutex<Local>>();
                let Ok(mut local) = state.lock() else { return };
                if let Quit::DrainingRemote(exit_code) = &mut local.quit {
                    if let Some(code) = code {
                        exit_code.get_or_insert(code);
                    }
                    api.prevent_exit();
                    return;
                }
                if code.is_some() {
                    return;
                }
                if local.reporting_failure || !matches!(local.quit, Quit::Running) {
                    api.prevent_exit();
                    return;
                }
                local.quit = Quit::DrainingRemote(None);
            }
            // Keep the embedded LAN listener available for the remote session's
            // final save. The main event loop can still queue incoming launches.
            if let Some(finish) = remote::begin_quit() {
                api.prevent_exit();
                let app = app.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    finish();
                    let handle = app.clone();
                    let _ = app.run_on_main_thread(move || {
                        continue_quit(&handle, |code| handle.exit(code), || {});
                    });
                });
            } else {
                continue_quit(app, |_| {}, || api.prevent_exit());
            }
        }
        RunEvent::Exit => {
            crate::client_language::finish(app);
            let done = app
                .state::<Mutex<Local>>()
                .lock()
                .ok()
                .and_then(|mut local| {
                    local.quit = Quit::StoppingLocal(None);
                    local.done.take()
                });
            remote::finish_on_quit();
            app.state::<Shell>().request_stop();
            let wait = Duration::from_secs(15)
                + torrplay::SHUTDOWN_TIMEOUT_DEFAULT
                + torrplay::RUNTIME_SHUTDOWN;
            if let Some(done) = done
                && done.recv_timeout(wait).is_err()
            {
                tracing::warn!("macOS quit could not wait for server shutdown");
            }
            if let Some(players) = NativePlayers::current(app) {
                players.withdraw_installed_playlist_on_exit();
            }
            let queued = app
                .state::<Mutex<Local>>()
                .lock()
                .map_or_else(|_| Vec::new(), |mut local| local.finish_launches())
                .into_iter()
                .map(Launch::serialize)
                .collect::<Vec<_>>();
            if !queued.is_empty() {
                let retained = instance::private_directory()
                    .map_err(anyhow::Error::from)
                    .and_then(|directory| RetainedLaunches::write(&directory, &queued));
                let Ok(reference) = retained else {
                    tracing::error!("could not retain the queued desktop launches");
                    return;
                };
                app.cleanup_before_exit();
                let mut env = tauri::Env::default();
                env.args_os = vec![
                    std::env::args_os().next().unwrap_or_default(),
                    RESTORE.into(),
                    reference.into(),
                ];
                tauri::process::restart(&env);
            }
        }
        RunEvent::Opened { urls } => {
            let requests: Vec<_> = urls.iter().filter_map(opening::request_of_url).collect();
            if !requests.is_empty() {
                dispatch(app, Launch::Local(Vec::new(), requests), None);
            }
        }
        RunEvent::Reopen { .. } => {
            dispatch(app, Launch::Local(Vec::new(), Vec::new()), None);
        }
        _ => {}
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_final_launch_snapshot_closes_admission() {
        let mut local = Local {
            quit: Quit::StoppingLocal(None),
            ..Local::default()
        };
        let launch = || {
            Launch::parse(
                vec!["--server=https://torrplay.example".into()],
                Path::new("/"),
            )
        };
        assert!(local.enqueue([launch()]));
        assert!(!local.enqueue((0..opening::launches::MAX_COUNT).map(|_| launch())));
        assert_eq!(local.finish_launches().len(), 1);
        assert!(!local.enqueue([launch()]));
        assert!(local.queued.is_empty());
    }

    #[test]
    fn an_entirely_rejected_restore_batch_leaves_no_accepted_startup() {
        let arguments = ["--unknown-first-option", "--unknown-second-option"];
        let temporary = tempfile::tempdir().unwrap();
        let reference = RetainedLaunches::write(
            temporary.path(),
            &arguments.map(|option| QueuedLaunch::Arguments(vec![option.into()])),
        )
        .unwrap();
        let batch =
            RetainedLaunches::read(temporary.path(), &reference, Path::new("/launch-directory"))
                .unwrap();
        let mut attempted = Vec::new();
        let accepted = dispatch_initial(batch.launches, None, |launch, config| {
            assert!(config.is_none());
            let Launch::Local(options, _) = launch else {
                panic!("expected a restored local launch");
            };
            attempted.extend(options.iter().cloned());
            local_config(options).is_ok()
        });
        assert_eq!(attempted, arguments);
        assert!(!accepted);
    }

    #[test]
    fn a_bad_restored_local_launch_does_not_abort_the_following_remote_launch() {
        let bad = vec!["--invented-local-option".into()];
        let remote = vec!["--server=https://torrplay.example".into()];
        let temporary = tempfile::tempdir().unwrap();
        let reference = RetainedLaunches::write(
            temporary.path(),
            &[
                QueuedLaunch::Arguments(bad.clone()),
                QueuedLaunch::Arguments(remote.clone()),
            ],
        )
        .unwrap();
        let directory = Path::new("/launch-directory");
        let batch = RetainedLaunches::read(temporary.path(), &reference, directory).unwrap();
        assert!(matches!(
            batch.launches.as_slice(),
            [Launch::Local(options, _), Launch::Remote(Ok(target))]
                if options == &bad && target.arguments() == remote
        ));
        assert!(matches!(startup(bad, directory), Err(code) if code == ExitCode::from(2)));
    }

    #[test]
    fn retained_batches_enforce_count_and_file_size_before_dispatch() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let oversized: Vec<_> = (0..=opening::launches::MAX_COUNT)
            .map(|_| QueuedLaunch::Arguments(Vec::new()))
            .collect();
        assert!(RetainedLaunches::write(directory.path(), &oversized).is_err());
        let reference = RetainedLaunches::write(directory.path(), &oversized[..1])?;
        let path = directory.path().join(&reference);
        File::options()
            .write(true)
            .open(&path)?
            .set_len(MAX_RETAINED_BYTES + 1)?;
        assert!(RetainedLaunches::read(directory.path(), &reference, directory.path()).is_err());
        Ok(())
    }

    #[test]
    fn a_retained_batch_larger_than_the_argument_limit_uses_a_short_reference() -> anyhow::Result<()>
    {
        let temporary = tempfile::tempdir()?;
        let argument = |n| format!("--server=https://{n}.launch-batch.example");
        let queued: Vec<_> = (0..8_000)
            .map(|n| QueuedLaunch::Arguments(vec![argument(n)]))
            .collect();
        let reference = RetainedLaunches::write(temporary.path(), &queued)?;
        let path = temporary.path().join(&reference);
        assert!(path.metadata()?.len() > 256 * 1024);
        assert!(reference.len() < 64);
        // Parsing a forwarded restart must leave the file for the owner.
        assert!(matches!(
            startup(vec![RESTORE.into(), reference.clone()], temporary.path()),
            Ok(Startup::Restore(found)) if found == reference
        ));
        let batch = RetainedLaunches::read(temporary.path(), &reference, temporary.path())?;
        assert_eq!(batch.launches.len(), queued.len());
        for (n, launch) in batch.launches.into_iter().enumerate() {
            assert!(
                matches!(launch, Launch::Remote(Ok(target)) if target.arguments() == [argument(n)])
            );
        }
        RetainedLaunches::remove(batch.path);
        assert!(!path.try_exists()?);
        Ok(())
    }

    #[test]
    fn forwarded_local_paths_keep_the_launch_directory_after_restarting() {
        let launch = Launch::parse(
            [
                "--data-dir",
                "library",
                "--download-dir=media",
                "--log-filter=torrplay=debug",
                "invented.torrent",
            ]
            .map(str::to_owned)
            .to_vec(),
            Path::new("/second-launch"),
        );
        let QueuedLaunch::Arguments(arguments) = launch.serialize() else {
            panic!("a local launch should retain its arguments");
        };
        let Launch::Local(options, requests) =
            Launch::parse(arguments, Path::new("/original-instance"))
        else {
            panic!("restarting should preserve the local target");
        };
        assert_eq!(
            options,
            [
                "--data-dir",
                "/second-launch/library",
                "--download-dir=/second-launch/media",
                "--log-filter=torrplay=debug",
            ]
        );
        assert_eq!(
            requests,
            [Request::File("/second-launch/invented.torrent".into())]
        );
    }
}
