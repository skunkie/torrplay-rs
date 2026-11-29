// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::cell::{Cell, RefCell};
use std::io::{self, BufRead, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use gpui::{
    App, Application, Bounds, Context, FocusHandle, MouseButton, PathBuilder, Pixels, Point,
    ScrollHandle, Subscription, Task, Timer, TitlebarOptions, Window, WindowBounds, WindowOptions,
    canvas, div, point, prelude::*, px, rgb, size,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use url::Url;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, CreateWindowAux, WindowClass,
};
use x11rb::rust_connection::RustConnection;

mod playback_state;
mod track_menu;

use playback_state::{PROPERTIES, PlaybackEvents, PlaybackState, Track, TrackKind};

use track_menu::{MENU_RIGHT, MENU_WIDTH, TrackMenu};

const CONTROLS_HEIGHT: f32 = 86.0;
const POLL_INTERVAL: Duration = Duration::from_millis(150);
const MAX_URL_BYTES: u64 = 16 * 1024;
const EPISODE_START_TIMEOUT: Duration = Duration::from_secs(12);

type CurrentReporter = Rc<RefCell<Option<Rc<ProgressReporter>>>>;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next();
    if mode.as_deref() == Some(std::ffi::OsStr::new("--mpv-version")) {
        let status = Command::new(mpv_path(std::env::current_exe().ok().as_deref()))
            .args(["--no-config", "--version"])
            .status()
            .context("start mpv")?;
        if !status.success() {
            bail!("mpv exited with {status}");
        }
        return Ok(());
    }
    let managed = mode.as_deref() == Some(std::ffi::OsStr::new("--desktop-session"));
    let reporter = match mode.as_deref().and_then(|argument| argument.to_str()) {
        None if mode.is_none() => None,
        Some("--desktop-session") => {
            let start = args
                .next()
                .and_then(|argument| argument.to_str()?.parse::<f64>().ok())
                .filter(|start| start.is_finite() && *start >= 0.0)
                .context("expected a finite, nonnegative start position in seconds")?;
            if args.next().is_some() {
                bail!("expected only a start position after --desktop-session");
            }
            Some(Rc::new(ProgressReporter::new(start, 0)))
        }
        _ => bail!("unrecognized player argument"),
    };
    if std::env::var_os("DISPLAY").is_none_or(|display| display.is_empty()) {
        bail!("the GPUI player needs an X11 display");
    }
    // Accept the URL over stdin so scoped playback tokens stay out of process arguments.
    let mut input = String::new();
    if managed {
        io::stdin()
            .lock()
            .take(MAX_URL_BYTES + 1)
            .read_line(&mut input)?;
    } else {
        io::stdin()
            .take(MAX_URL_BYTES + 1)
            .read_to_string(&mut input)?;
    }
    if input.len() as u64 > MAX_URL_BYTES {
        bail!("the playback URL is too long");
    }
    let url = playback_url(input.trim_end_matches(['\r', '\n']))?;
    let russian = sys_locale::get_locale().is_some_and(|locale| locale.starts_with("ru"));
    let failed = Rc::new(Cell::new(false));
    let failed_in_app = failed.clone();
    let reporter = Rc::new(RefCell::new(reporter));
    let playback_reporter = reporter.clone();
    let (owner, commands) = if managed {
        let (owner, commands) = PlaybackOwner::listen();
        (Some(owner.clone()), Some((owner, commands)))
    } else {
        (None, None)
    };

    Application::new().run(move |cx: &mut App| {
        cx.on_window_closed(|cx| {
            // GPUI's X11 close callback still holds the platform state borrow.
            cx.spawn(async |cx| {
                let _ = cx.update(|cx| cx.quit());
            })
            .detach();
        })
        .detach();
        let options = WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some("TorrPlay Player".into()),
                ..Default::default()
            }),
            window_bounds: Some(WindowBounds::centered(size(px(832.0), px(528.0)), cx)),
            window_min_size: Some(size(px(600.0), px(230.0))),
            ..Default::default()
        };
        let playback_failed = failed_in_app.clone();
        let result = cx.open_window(options, move |window, cx| {
            cx.new(|cx| {
                Player::new(
                    &url,
                    playback_reporter,
                    commands,
                    window,
                    cx,
                    russian,
                    playback_failed,
                )
            })
        });
        match result {
            Ok(handle) => {
                if let Some(owner) = owner {
                    cx.spawn(async move |cx| {
                        while !owner.closed.load(Ordering::Acquire) {
                            if owner.focus.swap(false, Ordering::AcqRel) {
                                let _ = handle.update(cx, |_, window, _| window.activate_window());
                            }
                            Timer::after(POLL_INTERVAL).await;
                        }
                        let _ = cx.update(|cx| cx.quit());
                    })
                    .detach();
                }
            }
            Err(error) => {
                eprintln!("could not open the GPUI window: {error:#}");
                failed_in_app.set(true);
                cx.quit();
            }
        }
    });
    if failed.get() {
        bail!("the GPUI player encountered a playback error");
    }
    if let Some(reporter) = reporter.borrow().as_ref() {
        reporter.finish()?;
    }
    Ok(())
}

#[derive(Default)]
struct PlaybackOwner {
    focus: AtomicBool,
    closed: AtomicBool,
}

#[derive(Clone, Copy, Deserialize)]
struct EpisodeButtons {
    previous: bool,
    next: bool,
}

#[derive(Deserialize)]
struct LoadEpisode {
    url: String,
    start_at: f64,
    sequence: u64,
    buttons: Option<EpisodeButtons>,
}

enum OwnerCommand {
    Buttons(EpisodeButtons),
    Load(LoadEpisode),
    Rejected,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum EpisodeDirection {
    Previous,
    Next,
}

impl PlaybackOwner {
    fn listen() -> (Arc<Self>, Receiver<OwnerCommand>) {
        let owner = Arc::new(Self::default());
        let signals = owner.clone();
        let (send, commands) = mpsc::sync_channel(4);
        std::thread::spawn(move || {
            let mut input = io::stdin().lock();
            let mut byte = [0];
            let mut message = String::new();
            while input.read_exact(&mut byte).is_ok() {
                let command = match byte[0] {
                    b'f' => {
                        signals.focus.store(true, Ordering::Release);
                        continue;
                    }
                    b'r' => OwnerCommand::Rejected,
                    b'b' | b'l' => {
                        message.clear();
                        if (&mut input)
                            .take(MAX_URL_BYTES + 1024)
                            .read_line(&mut message)
                            .is_err()
                            || !message.ends_with('\n')
                        {
                            break;
                        }
                        let parsed = if byte[0] == b'b' {
                            serde_json::from_str(&message).map(OwnerCommand::Buttons)
                        } else {
                            serde_json::from_str(&message).map(OwnerCommand::Load)
                        };
                        let Ok(command) = parsed else { break };
                        command
                    }
                    _ => break,
                };
                if send.send(command).is_err() {
                    break;
                }
            }
            signals.closed.store(true, Ordering::Release);
        });
        (owner, commands)
    }
}

fn playback_url(input: &str) -> Result<Url> {
    let url = Url::parse(input).context("invalid playback URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("expected an HTTP or HTTPS stream URL without user information");
    }
    Ok(url)
}

struct ProgressReporter {
    start: f64,
    sequence: u64,
    last: Cell<Option<PlaybackState>>,
    completed: Cell<bool>,
    next_report: Cell<Instant>,
}

impl ProgressReporter {
    fn new(start: f64, sequence: u64) -> Self {
        Self {
            start,
            sequence,
            last: Cell::new(None),
            completed: Cell::new(false),
            next_report: Cell::new(Instant::now()),
        }
    }

    fn sample(&self, state: PlaybackState) -> io::Result<()> {
        if state.ended {
            if !self.completed.get()
                && let Some(last) = self.last.get()
                && let Some(duration) = last.duration
            {
                self.completed.set(true);
                self.report(
                    "completed",
                    PlaybackState {
                        position: duration,
                        ..last
                    },
                )?;
            }
            return Ok(());
        }
        let Some(duration) = state.duration else {
            return Ok(());
        };
        if !state.seekable
            || !state.position_known
            || (self.last.get().is_none() && state.position + 1.0 < self.start.min(duration))
        {
            return Ok(());
        }
        self.completed.set(false);
        self.last.set(Some(state));
        let now = Instant::now();
        if now >= self.next_report.get() {
            self.report("position", state)?;
            self.next_report.set(now + Duration::from_secs(1));
        }
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        if let Some(state) = self.last.get() {
            self.report("closed", state)?;
        }
        Ok(())
    }

    fn request_episode(&self, direction: EpisodeDirection) -> io::Result<()> {
        let state = self.last.get();
        self.write(json!({
            "event": "switch",
            "sequence": self.sequence,
            "direction": direction,
            "position": state.map(|state| {
                if self.completed.get() { state.duration.unwrap_or(state.position) } else { state.position }
            }),
            "duration": state.and_then(|state| state.duration),
            "completed": self.completed.get(),
        }))
    }

    fn report(&self, event: &str, state: PlaybackState) -> io::Result<()> {
        self.write(json!({
            "event": event,
            "sequence": self.sequence,
            "position": state.position,
            "duration": state.duration,
        }))
    }

    fn write(&self, message: Value) -> io::Result<()> {
        let mut output = io::stdout().lock();
        writeln!(output, "{message}")?;
        output.flush()
    }
}

fn mpv_path(player: Option<&Path>) -> PathBuf {
    player
        .map(|path| path.with_file_name("mpv"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("mpv"))
}

struct VideoSurface {
    connection: RustConnection,
    window: u32,
}

impl VideoSurface {
    fn attach(window: &Window) -> Result<Self> {
        let (connection, screen) = x11rb::connect(None).context("connect to the X11 display")?;
        Self::new(connection, screen, window)
    }

    fn new(connection: RustConnection, screen: usize, window: &Window) -> Result<Self> {
        let screen = &connection.setup().roots[screen];
        let parent = gpui_window(&connection, screen.root)?;
        let id = connection.generate_id()?;
        let (width, height) = video_size(window);
        connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                id,
                parent,
                0,
                0,
                width,
                height,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().background_pixel(screen.black_pixel),
            )?
            .check()?;
        connection.map_window(id)?.check()?;
        Ok(Self {
            connection,
            window: id,
        })
    }

    fn layout(&self, window: &Window, menu_open: bool) -> Result<()> {
        let (width, height) = video_size(window);
        // A separate native child window draws above GPUI. Leave a strip
        // beside the video while the track menu is visible.
        let width = if menu_open {
            let reserved = ((MENU_WIDTH + MENU_RIGHT * 2.0) * window.scale_factor()).round() as u16;
            width.saturating_sub(reserved).max(1)
        } else {
            width
        };
        self.connection.configure_window(
            self.window,
            &ConfigureWindowAux::new()
                .width(u32::from(width))
                .height(u32::from(height)),
        )?;
        self.connection.flush()?;
        Ok(())
    }
}

fn gpui_window(connection: &RustConnection, root: u32) -> Result<u32> {
    // GPUI 0.2.2's X11 HasWindowHandle implementation panics. This process
    // opens one GPUI window, which GPUI tags with its PID before mapping it.
    let pid_atom = connection.intern_atom(true, b"_NET_WM_PID")?.reply()?.atom;
    let top_level = connection.query_tree(root)?.reply()?.children;
    for &id in top_level.iter().rev() {
        let pid = connection.get_property(false, id, pid_atom, AtomEnum::CARDINAL, 0, 1)?;
        if pid
            .reply()
            .ok()
            .and_then(|property| property.value32()?.next())
            == Some(std::process::id())
        {
            return Ok(id);
        }
    }
    // A reparenting window manager may already have put it inside a frame.
    for id in top_level.into_iter().rev() {
        if let Ok(frame) = connection.query_tree(id)?.reply() {
            for child in frame.children {
                let pid =
                    connection.get_property(false, child, pid_atom, AtomEnum::CARDINAL, 0, 1)?;
                if pid
                    .reply()
                    .ok()
                    .and_then(|property| property.value32()?.next())
                    == Some(std::process::id())
                {
                    return Ok(child);
                }
            }
        }
    }
    bail!("could not find the GPUI window on X11");
}

fn video_size(window: &Window) -> (u16, u16) {
    let viewport = window.viewport_size();
    let scale = window.scale_factor();
    let width = f32::from(viewport.width) * scale;
    let height = f32::from(viewport.height - px(CONTROLS_HEIGHT)) * scale;
    (
        width.round().max(1.0) as u16,
        height.round().max(1.0) as u16,
    )
}

struct Playback {
    child: Child,
    ipc: UnixStream,
    events: PlaybackEvents,
    surface: Rc<VideoSurface>,
    reporter: Option<Rc<ProgressReporter>>,
}

impl Playback {
    fn start(
        surface: Rc<VideoSurface>,
        url: &Url,
        reporter: Option<Rc<ProgressReporter>>,
        volume: f64,
        muted: bool,
    ) -> Result<Self> {
        let (ipc, child_ipc) = UnixStream::pair()?;
        ipc.set_nonblocking(true)?;
        let mut command = Command::new(mpv_path(std::env::current_exe().ok().as_deref()));
        command
            .args([
                "--no-config",
                "--no-terminal",
                "--no-ytdl",
                "--no-osc",
                "--vo=gpu",
                "--gpu-context=x11egl",
                "--gpu-sw",
                "--title=TorrPlay playback",
                "--input-ipc-client=fd://0",
                "--idle=once",
                "--keep-open=yes",
                "--volume-max=100",
            ])
            .arg(format!("--wid={}", surface.window))
            .arg(format!("--volume={volume}"))
            .arg(if muted { "--mute=yes" } else { "--mute=no" })
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(reporter) = &reporter {
            command.arg(format!("--start={}", reporter.start));
        }
        command.stdin(Stdio::from(OwnedFd::from(child_ipc)));
        let child = command.spawn().context("start mpv")?;
        let mut playback = Self {
            child,
            ipc,
            events: PlaybackEvents::default(),
            surface,
            reporter,
        };
        playback.load(url)?;
        Ok(playback)
    }

    fn load(&mut self, url: &Url) -> io::Result<()> {
        for (id, property) in PROPERTIES.into_iter().enumerate() {
            self.send(json!(["observe_property", id, property]))?;
        }
        self.send(json!(["loadfile", url.as_str()]))
    }

    fn send(&mut self, command: Value) -> io::Result<()> {
        let mut message = json!({ "command": command }).to_string();
        message.push('\n');
        self.ipc.write_all(message.as_bytes())
    }

    fn poll(&mut self) -> io::Result<Option<bool>> {
        let mut buffer = [0; 8192];
        for _ in 0..4 {
            match self.ipc.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => self.events.receive(&buffer[..count]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
        }
        if let Some(reporter) = &self.reporter {
            reporter.sample(self.events.state)?;
        }
        self.child
            .try_wait()
            .map(|status| status.map(|status| status.success()))
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        // Closing the inherited socket also tells mpv to quit if the parent exits abruptly.
        let _ = self.ipc.shutdown(std::net::Shutdown::Both);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slider {
    Seek,
    Volume,
}

impl Slider {
    fn index(self) -> usize {
        match self {
            Self::Seek => 0,
            Self::Volume => 1,
        }
    }
}

struct Player {
    playback: Option<Playback>,
    surface: Option<Rc<VideoSurface>>,
    reporter: CurrentReporter,
    commands: Option<(Arc<PlaybackOwner>, Receiver<OwnerCommand>)>,
    episode_buttons: Option<EpisodeButtons>,
    switching_episode: bool,
    resume_after_rejection: bool,
    episode_start: Option<Instant>,
    episode_error: bool,
    state: PlaybackState,
    focus: FocusHandle,
    track_buttons: [FocusHandle; 2],
    tracks: Rc<[Track]>,
    track_menu: Option<TrackMenu>,
    track_scroll: ScrollHandle,
    slider_bounds: [Rc<Cell<Bounds<Pixels>>>; 2],
    drag: Option<(Slider, f64)>,
    status: Option<&'static str>,
    russian: bool,
    failed: Rc<Cell<bool>>,
    _poll: Task<()>,
    _resize: Subscription,
}

impl Player {
    fn new(
        url: &Url,
        reporter: CurrentReporter,
        commands: Option<(Arc<PlaybackOwner>, Receiver<OwnerCommand>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
        russian: bool,
        failed: Rc<Cell<bool>>,
    ) -> Self {
        let mut surface = None;
        let playback = VideoSurface::attach(window)
            .and_then(|attached| {
                let attached = Rc::new(attached);
                surface = Some(attached.clone());
                let state = PlaybackState::default();
                Playback::start(
                    attached,
                    url,
                    reporter.borrow().clone(),
                    state.volume,
                    state.muted,
                )
            })
            .inspect_err(|error| {
                failed.set(true);
                eprintln!("could not start playback: {error:#}");
            })
            .ok();
        let status = playback.is_none().then_some(if russian {
            "Не удалось запустить воспроизведение"
        } else {
            "Could not start playback"
        });
        let resize = cx.observe_window_bounds(window, |player, window, cx| {
            player.layout_video(window, cx);
        });
        let player = cx.entity().downgrade();
        let poll = window.spawn(cx, async move |cx| {
            loop {
                Timer::after(POLL_INTERVAL).await;
                let active =
                    cx.update(|window, cx| player.update(cx, |player, cx| player.poll(window, cx)));
                if !matches!(active, Ok(Ok(true))) {
                    break;
                }
            }
        });
        let focus = cx.focus_handle();
        focus.focus(window);
        Self {
            playback,
            surface,
            reporter,
            commands,
            episode_buttons: None,
            switching_episode: false,
            resume_after_rejection: false,
            episode_start: None,
            episode_error: false,
            state: PlaybackState::default(),
            focus,
            track_buttons: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
            tracks: Rc::default(),
            track_menu: None,
            track_scroll: ScrollHandle::new(),
            slider_bounds: std::array::from_fn(|_| Rc::new(Cell::new(Bounds::default()))),
            drag: None,
            status,
            russian,
            failed,
            _poll: poll,
            _resize: resize,
        }
    }

    fn poll(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(command) = self.commands.as_ref().and_then(|(owner, commands)| {
            if owner.closed.load(Ordering::Acquire) {
                return None;
            }
            commands.try_recv().ok()
        }) {
            match command {
                OwnerCommand::Buttons(buttons) => self.episode_buttons = Some(buttons),
                OwnerCommand::Load(episode) => self.load_episode(episode, window, cx),
                OwnerCommand::Rejected => {
                    self.switching_episode = false;
                    self.episode_error = true;
                    if std::mem::take(&mut self.resume_after_rejection) {
                        self.send(json!(["set_property", "pause", false]), cx);
                    }
                }
            }
            cx.notify();
        }
        let Some(playback) = &mut self.playback else {
            return self.commands.is_some();
        };
        match playback.poll() {
            Ok(None) => {
                if let Some(deadline) = self.episode_start {
                    let ready = playback
                        .reporter
                        .as_ref()
                        .is_some_and(|report| report.last.get().is_some());
                    if ready {
                        self.episode_start = None;
                        self.switching_episode = false;
                        cx.notify();
                    } else if Instant::now() >= deadline {
                        self.finish(false, cx);
                        return self.commands.is_some();
                    }
                }
                let state = playback.events.state;
                let tracks = playback.events.tracks.clone();
                if state != self.state {
                    self.state = state;
                    cx.notify();
                }
                if !Rc::ptr_eq(&tracks, &self.tracks) {
                    self.tracks = tracks;
                    if self
                        .track_menu
                        .is_some_and(|menu| self.track_count(menu.kind) == 0)
                    {
                        self.close_track_menu(window, cx);
                    }
                    cx.notify();
                }
                return true;
            }
            Ok(Some(success)) => {
                self.finish(success, cx);
            }
            Err(error) => {
                eprintln!("could not read playback status: {error}");
                self.finish(false, cx);
            }
        }
        self.commands.is_some()
    }

    fn load_episode(&mut self, episode: LoadEpisode, window: &mut Window, cx: &mut Context<Self>) {
        self.close_track_menu(window, cx);
        self.track_menu = None;
        self.drag = None;
        self.tracks = Rc::default();
        let (volume, muted) = (self.state.volume, self.state.muted);
        self.state = PlaybackState {
            volume,
            muted,
            ..PlaybackState::default()
        };
        self.episode_buttons = episode.buttons;
        self.episode_error = false;
        self.resume_after_rejection = false;
        self.switching_episode = true;
        let reporter = Rc::new(ProgressReporter::new(episode.start_at, episode.sequence));
        self.reporter.replace(Some(reporter.clone()));
        // Dropping Playback closes and reaps the old mpv before it can send
        // any events through the new decoder's socket.
        self.playback = None;
        let started = playback_url(&episode.url).and_then(|url| {
            let surface = self.surface.clone().context("missing video surface")?;
            Playback::start(surface, &url, Some(reporter), volume, muted)
        });
        match started {
            Ok(playback) => {
                self.playback = Some(playback);
                self.status = None;
                self.failed.set(false);
                self.episode_start = Some(Instant::now() + EPISODE_START_TIMEOUT);
                self.layout_video(window, cx);
            }
            Err(_) => {
                self.switching_episode = false;
                self.finish(false, cx);
            }
        }
    }

    fn episode_enabled(&self, direction: EpisodeDirection) -> bool {
        !self.switching_episode
            && self.episode_buttons.is_some_and(|buttons| match direction {
                EpisodeDirection::Previous => buttons.previous,
                EpisodeDirection::Next => buttons.next,
            })
    }

    fn episode_button(&self, direction: EpisodeDirection, cx: &Context<Self>) -> impl IntoElement {
        let label = match direction {
            EpisodeDirection::Previous => self.text("Previous episode", "Предыдущая серия"),
            EpisodeDirection::Next => self.text("Next episode", "Следующая серия"),
        };
        control_button(
            label,
            ControlIcon::Episode(direction),
            self.episode_enabled(direction),
            move |player, _, cx| player.switch_episode(direction, cx),
            cx,
        )
    }

    fn switch_episode(&mut self, direction: EpisodeDirection, cx: &mut Context<Self>) {
        if !self.episode_enabled(direction) {
            return;
        }
        let requested = self
            .reporter
            .borrow()
            .as_ref()
            .is_some_and(|reporter| reporter.request_episode(direction).is_ok());
        self.switching_episode = requested;
        self.episode_error = !requested;
        if requested && !self.state.paused && !self.state.ended && self.playback.is_some() {
            self.resume_after_rejection = true;
            self.send(json!(["set_property", "pause", true]), cx);
        }
        cx.notify();
    }

    fn finish(&mut self, success: bool, cx: &mut Context<Self>) {
        if !success {
            self.failed.set(true);
        }
        self.playback = None;
        if self.episode_start.take().is_some() {
            self.switching_episode = false;
        }
        self.drag = None;
        self.track_menu = None;
        self.status = Some(match (success, self.russian) {
            (true, false) => "Playback ended",
            (true, true) => "Воспроизведение завершено",
            (false, false) => "Playback failed",
            (false, true) => "Не удалось воспроизвести файл",
        });
        cx.notify();
    }
}

impl Player {
    fn send(&mut self, command: Value, cx: &mut Context<Self>) {
        if let Some(playback) = &mut self.playback
            && let Err(error) = playback.send(command)
        {
            eprintln!("could not send a playback command: {error}");
            self.finish(false, cx);
        }
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.switching_episode {
            return;
        }
        if self.state.ended {
            self.send(json!(["seek", 0, "absolute+exact"]), cx);
            self.send(json!(["set_property", "pause", false]), cx);
        } else {
            self.send(json!(["cycle", "pause"]), cx);
        }
    }

    fn set_slider(&mut self, slider: Slider, fraction: f64, cx: &mut Context<Self>) {
        match slider {
            Slider::Seek => {
                if let Some(duration) = self
                    .state
                    .duration
                    .filter(|_| self.state.seekable && !self.switching_episode)
                {
                    self.send(json!(["seek", duration * fraction, "absolute+exact"]), cx);
                }
            }
            Slider::Volume => {
                self.send(json!(["set_property", "volume", 100.0 * fraction]), cx);
                if self.state.muted {
                    self.send(json!(["set_property", "mute", false]), cx);
                }
            }
        }
    }

    fn slider_fraction(&self, slider: Slider, position: Point<Pixels>) -> f64 {
        let bounds = self.slider_bounds[slider.index()].get();
        let offset = f32::from(position.x - bounds.origin.x);
        let width = f32::from(bounds.size.width).max(1.0);
        f64::from((offset / width).clamp(0.0, 1.0))
    }

    fn finish_drag(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        if let Some((slider, _)) = self.drag.take() {
            self.set_slider(slider, self.slider_fraction(slider, position), cx);
            cx.notify();
        }
    }

    fn slider(
        &self,
        slider: Slider,
        label: &'static str,
        fraction: f64,
        enabled: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let bounds = self.slider_bounds[slider.index()].clone();
        let accent = rgb(if slider == Slider::Seek {
            0x58bff7
        } else {
            0xf3f4f6
        });
        let fraction = fraction.clamp(0.0, 1.0) as f32;
        div()
            .id(label)
            .relative()
            .flex()
            .items_center()
            .h(px(24.0))
            .w_full()
            .child(
                canvas(move |layout, _, _| bounds.set(layout), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(4.0))
                    .rounded_full()
                    .bg(rgb(0x48505e))
                    .child(
                        div()
                            .h_full()
                            .w(gpui::relative(fraction))
                            .rounded_full()
                            .bg(accent),
                    )
                    .when(enabled, |track| {
                        track.child(
                            div()
                                .absolute()
                                .top(px(-3.0))
                                .left(gpui::relative(fraction))
                                .ml(px(-5.0))
                                .size(px(10.0))
                                .rounded_full()
                                .bg(accent),
                        )
                    }),
            )
            .when(enabled, |element| {
                element.cursor_pointer().on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |player, event: &gpui::MouseDownEvent, window, cx| {
                        player.focus.focus(window);
                        player.drag =
                            Some((slider, player.slider_fraction(slider, event.position)));
                        cx.notify();
                    }),
                )
            })
    }

    fn text(&self, english: &'static str, russian: &'static str) -> &'static str {
        if self.russian { russian } else { english }
    }
}

#[derive(Clone, Copy)]
enum ControlIcon {
    Play,
    Pause,
    Episode(EpisodeDirection),
    Volume { muted: bool },
    Fullscreen { active: bool },
    Audio,
    Subtitles,
}

fn control_button(
    label: &'static str,
    icon: ControlIcon,
    enabled: bool,
    action: impl Fn(&mut Player, &mut Window, &mut Context<Player>) + 'static,
    cx: &Context<Player>,
) -> impl IntoElement {
    div()
        .id(label)
        .flex()
        .items_center()
        .justify_center()
        .size(px(32.0))
        .flex_shrink_0()
        .rounded_md()
        .tooltip(move |_, cx| cx.new(|_| ControlTooltip(label)).into())
        .when(enabled, |button| {
            button
                .cursor_pointer()
                .hover(|style| style.bg(rgb(0x344153)))
                .on_click(cx.listener(move |player, _, window, cx| action(player, window, cx)))
        })
        .when(!enabled, |button| button.opacity(0.45))
        .child(control_icon(icon))
}

fn control_icon(icon: ControlIcon) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let at = |x, y| {
                let x = if matches!(icon, ControlIcon::Episode(EpisodeDirection::Previous)) {
                    24.0 - x
                } else {
                    x
                };
                bounds.origin + point(px(x), px(y))
            };
            let filled = matches!(
                icon,
                ControlIcon::Play | ControlIcon::Pause | ControlIcon::Episode(_)
            );
            let mut shape = if filled {
                PathBuilder::fill()
            } else {
                PathBuilder::stroke(px(2.0))
            };
            let mut path = |points: &[(f32, f32)], close: bool| {
                let Some((&(x, y), rest)) = points.split_first() else {
                    return;
                };
                shape.move_to(at(x, y));
                for &(x, y) in rest {
                    shape.line_to(at(x, y));
                }
                if close {
                    shape.close();
                }
            };
            match icon {
                ControlIcon::Episode(_) => {
                    path(&[(5.0, 5.0), (16.0, 12.0), (5.0, 19.0)], true);
                    path(
                        &[(17.0, 5.0), (19.0, 5.0), (19.0, 19.0), (17.0, 19.0)],
                        true,
                    );
                }
                ControlIcon::Play => path(&[(7.0, 4.0), (20.0, 12.0), (7.0, 20.0)], true),
                ControlIcon::Pause => {
                    path(&[(6.0, 5.0), (10.0, 5.0), (10.0, 19.0), (6.0, 19.0)], true);
                    path(
                        &[(14.0, 5.0), (18.0, 5.0), (18.0, 19.0), (14.0, 19.0)],
                        true,
                    );
                }
                ControlIcon::Volume { muted } => {
                    path(
                        &[
                            (4.0, 10.0),
                            (4.0, 14.0),
                            (8.0, 14.0),
                            (13.0, 18.0),
                            (13.0, 6.0),
                            (8.0, 10.0),
                        ],
                        true,
                    );
                    if muted {
                        path(&[(17.0, 10.0), (21.0, 14.0)], false);
                        path(&[(21.0, 10.0), (17.0, 14.0)], false);
                    } else {
                        path(
                            &[
                                (17.0, 9.0),
                                (18.4, 10.4),
                                (19.0, 12.0),
                                (18.4, 13.6),
                                (17.0, 15.0),
                            ],
                            false,
                        );
                    }
                }
                ControlIcon::Fullscreen { active } => {
                    let corner = if active {
                        [(9.0, 4.0), (9.0, 9.0), (4.0, 9.0)]
                    } else {
                        [(4.0, 9.0), (4.0, 4.0), (9.0, 4.0)]
                    };
                    path(&corner, false);
                    path(&corner.map(|(x, y)| (24.0 - x, y)), false);
                    path(&corner.map(|(x, y)| (x, 24.0 - y)), false);
                    path(&corner.map(|(x, y)| (24.0 - x, 24.0 - y)), false);
                }
                ControlIcon::Audio => {
                    for (x, top, bottom) in [
                        (5.0, 10.0, 14.0),
                        (9.5, 6.0, 18.0),
                        (14.0, 9.0, 15.0),
                        (18.5, 7.0, 17.0),
                    ] {
                        path(&[(x, top), (x, bottom)], false);
                    }
                }
                ControlIcon::Subtitles => {
                    path(
                        &[
                            (3.0, 8.0),
                            (6.0, 5.0),
                            (18.0, 5.0),
                            (21.0, 8.0),
                            (21.0, 16.0),
                            (18.0, 19.0),
                            (6.0, 19.0),
                            (3.0, 16.0),
                        ],
                        true,
                    );
                    for (left, right, y) in [
                        (7.0, 9.0, 11.0),
                        (11.5, 17.0, 11.0),
                        (7.0, 13.0, 15.0),
                        (15.5, 17.0, 15.0),
                    ] {
                        path(&[(left, y), (right, y)], false);
                    }
                }
            }
            if let Ok(path) = shape.build() {
                window.paint_path(path, rgb(0xf3f4f6));
            }
        },
    )
    .size(px(24.0))
}

struct ControlTooltip(&'static str);

impl Render for ControlTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(rgb(0x263040))
            .text_color(rgb(0xf3f4f6))
            .text_sm()
            .child(self.0)
    }
}

fn time_label(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

impl Render for Player {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fullscreen = window.is_fullscreen();
        let state = self.state;
        let shown_position = match (self.drag, state.duration) {
            (Some((Slider::Seek, fraction)), Some(duration)) => duration * fraction,
            _ => state.position,
        };
        let shown_volume = match self.drag {
            Some((Slider::Volume, fraction)) => fraction,
            _ if state.muted => 0.0,
            _ => state.volume / 100.0,
        };
        let (play_icon, play_label) = if state.paused || state.ended {
            (ControlIcon::Play, self.text("Play", "Воспроизвести"))
        } else {
            (ControlIcon::Pause, self.text("Pause", "Пауза"))
        };
        let mut bar = div()
            .flex()
            .flex_col()
            .justify_center()
            .gap_1()
            .px_4()
            .h(px(CONTROLS_HEIGHT))
            .flex_shrink_0()
            .bg(rgb(0x171b24))
            .text_color(rgb(0xf3f4f6))
            .text_sm();
        if let Some(status) = self.status {
            bar = bar
                .child(status)
                .when(self.episode_buttons.is_some(), |bar| {
                    bar.child(
                        div()
                            .flex()
                            .gap_1()
                            .child(self.episode_button(EpisodeDirection::Previous, cx))
                            .child(self.episode_button(EpisodeDirection::Next, cx)),
                    )
                });
        } else {
            let time = format!(
                "{} / {}",
                time_label(shown_position),
                state.duration.map_or_else(|| "—".to_owned(), time_label),
            );
            let seek_enabled =
                state.seekable && state.duration.is_some() && !self.switching_episode;
            bar = bar.child(
                div()
                    .flex()
                    .items_center()
                    .gap_4()
                    .child(
                        div().min_w_0().flex_1().child(
                            self.slider(
                                Slider::Seek,
                                self.text("Seek", "Перемотка"),
                                state
                                    .duration
                                    .map_or(0.0, |duration| shown_position / duration),
                                seek_enabled,
                                cx,
                            ),
                        ),
                    )
                    .child(div().flex_shrink_0().text_color(rgb(0xc6d1e0)).child(time)),
            );
            let mute_label = if state.muted {
                self.text("Unmute", "Включить звук")
            } else {
                self.text("Mute", "Выключить звук")
            };
            let fullscreen_label = if fullscreen {
                self.text("Exit fullscreen", "Выйти из полноэкранного режима")
            } else {
                self.text("Fullscreen", "На весь экран")
            };
            bar = bar.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .when(self.episode_buttons.is_some(), |row| {
                        row.child(self.episode_button(EpisodeDirection::Previous, cx))
                    })
                    .child(control_button(
                        play_label,
                        play_icon,
                        !self.switching_episode,
                        |player, _, cx| player.toggle_play(cx),
                        cx,
                    ))
                    .when(self.episode_buttons.is_some(), |row| {
                        row.child(self.episode_button(EpisodeDirection::Next, cx))
                    })
                    .child(control_button(
                        mute_label,
                        ControlIcon::Volume { muted: state.muted },
                        true,
                        |player, _, cx| player.send(json!(["cycle", "mute"]), cx),
                        cx,
                    ))
                    .child(div().w(px(80.0)).flex_shrink_0().px_1().child(self.slider(
                        Slider::Volume,
                        self.text("Volume", "Громкость"),
                        shown_volume,
                        true,
                        cx,
                    )))
                    .child(div().flex_1())
                    .when(self.track_count(TrackKind::Audio) != 0, |row| {
                        row.child(self.track_button(TrackKind::Audio, cx))
                    })
                    .when(self.track_count(TrackKind::Subtitle) != 0, |row| {
                        row.child(self.track_button(TrackKind::Subtitle, cx))
                    })
                    .child(control_button(
                        fullscreen_label,
                        ControlIcon::Fullscreen { active: fullscreen },
                        true,
                        |_, window, cx| {
                            window.toggle_fullscreen();
                            cx.notify();
                        },
                        cx,
                    )),
            );
        }
        if self.episode_error {
            bar = bar.child(self.text("Could not switch episodes", "Не удалось переключить серию"));
        }
        let video = div().relative().flex_1().min_h_0();
        let menu_panel = self
            .track_menu
            .map(|menu| self.track_panel(menu, window, cx));
        div()
            .id("player")
            .relative()
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x000000))
            .on_mouse_move(cx.listener(|player, event: &gpui::MouseMoveEvent, _, cx| {
                if let Some((slider, _)) = player.drag {
                    player.drag = event
                        .dragging()
                        .then(|| (slider, player.slider_fraction(slider, event.position)));
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|player, event: &gpui::MouseUpEvent, _, cx| {
                    player.finish_drag(event.position, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|player, event: &gpui::MouseUpEvent, _, cx| {
                    player.finish_drag(event.position, cx);
                }),
            )
            .on_key_down(
                cx.listener(|player, event: &gpui::KeyDownEvent, window, cx| {
                    let key = event.keystroke.key.as_str();
                    let modifiers = event.keystroke.modifiers;
                    if key == "tab" && !modifiers.control && !modifiers.alt && !modifiers.platform {
                        player.close_track_menu(window, cx);
                        if modifiers.shift {
                            window.focus_prev();
                        } else {
                            window.focus_next();
                        }
                        cx.stop_propagation();
                        return;
                    }
                    if event.keystroke.modifiers.modified() {
                        return;
                    }
                    if (!event.is_held || !matches!(key, "enter" | "space"))
                        && player.handle_track_key(key, window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                    match key {
                        "space" if !event.is_held => player.toggle_play(cx),
                        "p" if !event.is_held => {
                            player.switch_episode(EpisodeDirection::Previous, cx)
                        }
                        "n" if !event.is_held => player.switch_episode(EpisodeDirection::Next, cx),
                        "left" if player.state.seekable && !player.switching_episode => {
                            player.send(json!(["seek", -5, "relative"]), cx)
                        }
                        "right" if player.state.seekable && !player.switching_episode => {
                            player.send(json!(["seek", 5, "relative"]), cx)
                        }
                        "up" => player.set_slider(
                            Slider::Volume,
                            ((player.state.volume + 5.0) / 100.0).min(1.0),
                            cx,
                        ),
                        "down" => player.set_slider(
                            Slider::Volume,
                            ((player.state.volume - 5.0) / 100.0).max(0.0),
                            cx,
                        ),
                        "m" if !event.is_held => player.send(json!(["cycle", "mute"]), cx),
                        "f" if !event.is_held => window.toggle_fullscreen(),
                        "escape" if window.is_fullscreen() => window.toggle_fullscreen(),
                        _ => return,
                    }
                    cx.stop_propagation();
                }),
            )
            .child(video.when(menu_panel.is_some(), |video| {
                video.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|player, _, window, cx| {
                        player.close_track_menu(window, cx);
                    }),
                )
            }))
            .child(bar)
            .children(menu_panel)
    }
}
