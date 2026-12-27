// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::cell::{Cell, RefCell};
use std::io::{self, BufRead, Read, Write};
#[cfg(windows)]
use std::os::windows::process::CommandExt as _;
#[cfg(unix)]
use std::os::{fd::OwnedFd, unix::net::UnixStream};
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::process::{Child, Command, ExitCode, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use gpui::{
    App, Application, Bounds, Context, Div, FocusHandle, FontWeight, MouseButton, PathBuilder,
    Pixels, Point, RenderImage, ScrollHandle, Task, Timer, TitlebarOptions, Window, WindowBounds,
    WindowOptions, canvas, div, img, linear_color_stop, linear_gradient, point, prelude::*, px,
    rgb, rgba, size,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use smol::{channel, future};
use url::{Host, Url};

#[cfg(target_os = "linux")]
mod linux_video;
#[cfg(any(windows, test))]
mod pending_writes;
mod playback_state;
mod surface_frames;
#[cfg(target_os = "linux")]
mod title_bar;
mod track_menu;
#[cfg(windows)]
mod windows_ipc;

#[cfg(unix)]
type RendererIpc = UnixStream;
#[cfg(windows)]
use windows_ipc::RendererIpc;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

#[cfg(target_os = "linux")]
use gpui::{Subscription, WindowDecorations};
#[cfg(target_os = "linux")]
use linux_video::VideoSurface;
use surface_frames::SurfaceFrames;

use playback_state::{PROPERTIES, PlaybackEvents, PlaybackState, Track, TrackKind};

use track_menu::TrackMenu;

const TITLE: &str = "TorrPlayer";
const CONTROLS_HEIGHT: f32 = 100.0;
const BAR_BUTTON_SIZE: f32 = 44.0;
const SLIDER_HEIGHT: f32 = 24.0;
const SEEK_TIME_FONT_SIZE: f32 = 13.0;
// Room for HH:MM:SS at the seek row's text size.
const SEEK_TIME_WIDTH_MIN_PX: f32 = 64.0;
const CONTROL_ROW_GAP: f32 = 4.0;
const FALLBACK_CONTROLS_HEIGHT: f32 = CONTROLS_HEIGHT + BAR_BUTTON_SIZE + 2.0 * CONTROL_ROW_GAP;
const SEEK_SECONDS: i32 = 10;

// The native player uses the same dark playback palette as client/src/app.css.
const ACCENT: u32 = 0x38bdf8;
const ACCENT_TEXT: u32 = 0x7dd3fc;
const ARRIVING_TEXT: u32 = 0xf9a8d4;
const ON_ACCENT: u32 = 0x082f49;
const HERO_TEXT: u32 = 0xf8fafc;
const HERO_MUTED: u32 = 0xcbd5e1;
const SURFACE: u32 = 0x0f172a;
const TILE: u32 = 0x1e293b;
const RAISED: u32 = 0x334155;
const FOCUS: u32 = 0xfbbf24;
const POLL_INTERVAL: Duration = Duration::from_millis(150);
const SURFACE_IDLE_POLL_INTERVAL: Duration = Duration::from_millis(50);
const OVERLAY_TIMEOUT: Duration = Duration::from_secs(2);
const RENDERER_START_TIMEOUT: Duration = Duration::from_secs(3);
const URL_MAX_BYTES: u64 = 16 * 1024;
const EPISODE_START_TIMEOUT: Duration = Duration::from_secs(12);

type CurrentReporter = Rc<RefCell<Option<Rc<ProgressReporter>>>>;

#[cfg(target_os = "linux")]
fn player_desktop_id(edition: Option<&str>) -> &'static str {
    match edition {
        Some("client") => "org.torrplay.client.player",
        _ => "org.torrplay.desktop.player",
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

fn surface_helper(executable: &std::path::Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let contents = executable.parent()?.parent()?;
        Some(contents.join("Helpers/TorrPlayerRenderer.app/Contents/MacOS/torrplay-mpv-surface"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(executable.with_file_name(format!(
            "torrplay-mpv-surface{}",
            std::env::consts::EXE_SUFFIX
        )))
    }
}

fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let mode = args.next();
    #[cfg(target_os = "linux")]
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
    let helper = std::env::current_exe()
        .ok()
        .and_then(|executable| surface_helper(&executable))
        .filter(|path| path.is_file());
    if mode.as_deref() == Some(std::ffi::OsStr::new("--surface-version")) {
        let status = Command::new(helper.context("find the libmpv renderer")?)
            .arg("--version")
            .status()
            .context("start the libmpv renderer")?;
        if !status.success() {
            bail!("the libmpv renderer exited with {status}");
        }
        return Ok(());
    }
    #[cfg(windows)]
    let _setup_lease = {
        let executable = std::env::current_exe().context("locate TorrPlayer")?;
        let client = executable
            .parent()
            .filter(|directory| {
                directory
                    .file_name()
                    .is_some_and(|name| name == "TorrPlayer")
            })
            .and_then(|directory| directory.parent())
            .map(|directory| directory.join("torrplay-client.exe"))
            .filter(|client| client.is_file());
        client
            .map(|client| {
                let lease = torrplay_help_install::viewer_lease(&executable)?;
                if torrplay_help_install::updating(&client)? {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                Ok::<_, io::Error>(lease)
            })
            .transpose()
            .context("lease TorrPlayer while it is open")?
    };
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
    #[cfg(target_os = "linux")]
    if std::env::var_os("DISPLAY").is_none_or(|display| display.is_empty()) {
        bail!("the GPUI player needs an X11 display");
    }
    #[cfg(not(target_os = "linux"))]
    if helper.is_none() {
        bail!("TorrPlayer needs its bundled libmpv renderer");
    }
    // Accept the URL over stdin so scoped playback tokens stay out of process arguments.
    let mut input = String::new();
    if managed {
        io::stdin()
            .lock()
            .take(URL_MAX_BYTES + 1)
            .read_line(&mut input)?;
    } else {
        io::stdin()
            .take(URL_MAX_BYTES + 1)
            .read_to_string(&mut input)?;
    }
    if input.len() as u64 > URL_MAX_BYTES {
        bail!("the playback URL is too long");
    }
    let url = playback_url(input.trim_end_matches(['\r', '\n']))?;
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
        #[cfg(target_os = "macos")]
        {
            let reporter = playback_reporter.clone();
            let failed = failed_in_app.clone();
            cx.on_app_quit(move |_| {
                let reporter = reporter.clone();
                let failed = failed.clone();
                // GPUI clears the windows and releases their playback before
                // polling this future. AppKit then terminates the process.
                async move {
                    if let Err(error) = finish_session(failed.get(), &reporter) {
                        eprintln!("{error:#}");
                        std::process::exit(1);
                    }
                }
            })
            .detach();
        }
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
                title: Some(TITLE.into()),
                ..Default::default()
            }),
            window_bounds: Some(WindowBounds::centered(size(px(832.0), px(528.0)), cx)),
            // Leave room for one full track menu row above the taller fallback footer.
            window_min_size: Some(size(
                px(600.0),
                px(if helper.is_some() { 230.0 } else { 260.0 }),
            )),
            #[cfg(target_os = "linux")]
            window_decorations: Some(WindowDecorations::Client),
            #[cfg(target_os = "linux")]
            app_id: Some(
                player_desktop_id(std::env::var("TORRPLAY_DESKTOP_EDITION").ok().as_deref()).into(),
            ),
            ..Default::default()
        };
        let playback_failed = failed_in_app.clone();
        let result = cx.open_window(options, move |window, cx| {
            cx.new(|cx| {
                Player::new(
                    &url,
                    helper,
                    playback_reporter,
                    commands,
                    window,
                    cx,
                    playback_failed,
                )
            })
        });
        match result {
            Ok(handle) => {
                #[cfg(target_os = "linux")]
                if let Err(error) = linux_video::install_icon() {
                    eprintln!("could not set the TorrPlayer icon: {error:#}");
                }
                #[cfg(target_os = "macos")]
                cx.activate(true);
                if let Some(owner) = owner {
                    cx.spawn(async move |cx| {
                        while !owner.closed.load(Ordering::Acquire) {
                            if owner.focus.swap(false, Ordering::AcqRel) {
                                let _ = handle.update(cx, |_, window, cx| {
                                    if cfg!(target_os = "macos") {
                                        cx.activate(true);
                                    }
                                    window.activate_window();
                                });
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
    finish_session(failed.get(), &reporter)
}

fn finish_session(failed: bool, reporter: &CurrentReporter) -> Result<()> {
    if failed {
        bail!("the GPUI player encountered a playback error");
    }
    if let Some(reporter) = reporter.borrow_mut().take() {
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
    season: i32,
    number: i32,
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
    Recovery(RecoveryAction),
}

#[derive(Clone, Copy)]
enum RecoveryAction {
    Retry,
    Add,
}

impl RecoveryAction {
    fn event(self) -> &'static str {
        match self {
            Self::Retry => "retry",
            Self::Add => "add",
        }
    }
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
                    b'y' => OwnerCommand::Recovery(RecoveryAction::Retry),
                    b'a' => OwnerCommand::Recovery(RecoveryAction::Add),
                    b'b' | b'l' => {
                        message.clear();
                        if (&mut input)
                            .take(URL_MAX_BYTES + 1024)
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

#[derive(Clone, Copy, Default)]
enum BufferPreset {
    #[default]
    Standard,
    Larger,
    Largest,
}

impl BufferPreset {
    fn from_name(name: Option<&str>) -> Self {
        match name {
            Some("standard") => Self::Standard,
            Some("larger") => Self::Larger,
            Some("largest") => Self::Largest,
            _ => Self::default(),
        }
    }

    fn limits(self) -> (&'static str, &'static str) {
        match self {
            Self::Standard => ("5", "64MiB"),
            Self::Larger => ("10", "96MiB"),
            Self::Largest => ("15", "128MiB"),
        }
    }
}

fn load_command(url: &Url, buffer: BufferPreset) -> Value {
    let loopback = match url.host() {
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.to_canonical().is_loopback(),
        Some(Host::Domain("localhost" | "localhost.")) => true,
        _ => false,
    };
    if loopback {
        // The local server already fetches torrent pieces ahead of mpv's reads.
        // Named arguments work across mpv versions with different loadfile positions.
        let (seconds, bytes) = buffer.limits();
        return json!({
            "name": "loadfile",
            "url": url.as_str(),
            "options": { "cache-secs": seconds, "demuxer-max-bytes": bytes },
        });
    }
    json!(["loadfile", url.as_str()])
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
        if let Some((event, state)) = self.sample_event(state, Instant::now()) {
            self.report(event, state)?;
        }
        Ok(())
    }

    fn sample_event(
        &self,
        state: PlaybackState,
        now: Instant,
    ) -> Option<(&'static str, PlaybackState)> {
        if state.ended {
            if !self.completed.get()
                && let Some(last) = self.last.get()
                && let Some(duration) = last.duration
            {
                self.completed.set(true);
                return Some((
                    "completed",
                    PlaybackState {
                        position: duration,
                        ..last
                    },
                ));
            }
            return None;
        }
        let duration = state.duration?;
        if !state.seekable
            || !state.position_known
            || (self.last.get().is_none() && state.position + 1.0 < self.start.min(duration))
        {
            return None;
        }
        self.last.set(Some(state));
        // The desktop needs the first position to distinguish a quick
        // replay followed by close from the reset that follows EOF.
        if self.completed.replace(false) || now >= self.next_report.get() {
            self.next_report.set(now + Duration::from_secs(1));
            return Some(("position", state));
        }
        None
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

#[cfg(target_os = "linux")]
fn mpv_path(player: Option<&Path>) -> PathBuf {
    player
        .map(|path| path.with_file_name("mpv"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("mpv"))
}

#[derive(Clone)]
enum VideoTarget {
    Surface(PathBuf),
    #[cfg(target_os = "linux")]
    X11(Rc<VideoSurface>),
}

#[cfg(target_os = "linux")]
impl VideoTarget {
    fn new(helper: Option<PathBuf>, window: &Window) -> Result<Self> {
        match helper {
            Some(helper) => Ok(Self::Surface(helper)),
            None => VideoSurface::attach(window).map(|surface| Self::X11(Rc::new(surface))),
        }
    }

    fn layout(&self, window: &Window, menu_open: bool) -> Result<()> {
        match self {
            Self::Surface(_) => Ok(()),
            Self::X11(surface) => surface.layout(window, menu_open),
        }
    }
}

struct Playback {
    child: Child,
    ipc: RendererIpc,
    events: PlaybackEvents,
    frames: Option<SurfaceFrames>,
    pending_load: Option<(Url, Instant)>,
    buffer: BufferPreset,
    reporter: Option<Rc<ProgressReporter>>,
}

impl Playback {
    fn start(
        target: &VideoTarget,
        url: &Url,
        reporter: Option<Rc<ProgressReporter>>,
        volume: f64,
        muted: bool,
        buffer: BufferPreset,
        frame_ready: &channel::Sender<()>,
    ) -> Result<Self> {
        let mute = if muted { "yes" } else { "no" };
        let start = reporter.as_ref().map_or(0.0, |reporter| reporter.start);
        let mut command = match target {
            VideoTarget::Surface(helper) => {
                let mut command = Command::new(helper);
                command
                    .arg(start.to_string())
                    .arg(volume.to_string())
                    .arg(mute)
                    .stdout(Stdio::piped());
                command
            }
            #[cfg(target_os = "linux")]
            VideoTarget::X11(surface) => {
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
                    .arg(format!("--mute={mute}"))
                    .arg(format!("--start={start}"))
                    .stdout(Stdio::null());
                command
            }
        };
        #[cfg(unix)]
        let ipc = {
            let (ipc, child_ipc) = UnixStream::pair()?;
            ipc.set_nonblocking(true)?;
            command.stdin(Stdio::from(OwnedFd::from(child_ipc)));
            ipc
        };
        #[cfg(windows)]
        command
            .arg(std::process::id().to_string())
            .stdin(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);
        let child = command.stderr(Stdio::null()).spawn().context("start mpv")?;
        #[cfg(windows)]
        let (child, ipc) = {
            let mut child = child;
            match RendererIpc::start(&mut child) {
                Ok(ipc) => (child, ipc),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(error);
                }
            }
        };
        let mut playback = Self {
            child,
            ipc,
            events: PlaybackEvents::default(),
            frames: None,
            pending_load: None,
            buffer,
            reporter,
        };
        if let Some(pipe) = playback.child.stdout.take() {
            playback.frames = Some(SurfaceFrames::start(pipe, frame_ready.clone())?);
            playback.pending_load = Some((url.clone(), Instant::now() + RENDERER_START_TIMEOUT));
        } else {
            playback.load(url)?;
        }
        Ok(playback)
    }

    fn load(&mut self, url: &Url) -> io::Result<()> {
        for (id, property) in PROPERTIES.into_iter().enumerate() {
            self.send(json!(["observe_property", id, property]))?;
        }
        self.send(load_command(url, self.buffer))
    }

    fn send(&mut self, command: Value) -> io::Result<()> {
        let mut message = json!({ "command": command }).to_string();
        message.push('\n');
        #[cfg(unix)]
        {
            self.ipc.write_all(message.as_bytes())
        }
        #[cfg(windows)]
        {
            self.ipc.enqueue(message.as_bytes())
        }
    }

    fn poll(&mut self) -> Result<Option<bool>> {
        if let Some((_, deadline)) = &self.pending_load {
            let frames = self
                .frames
                .as_mut()
                .context("missing libmpv frame reader")?;
            if frames.poll_finished()? {
                bail!("libmpv frame stream closed before playback started");
            }
            let running = self.child.try_wait()?.is_none();
            #[cfg(windows)]
            let running = running && self.ipc.connect()?;
            if running && frames.is_ready() {
                if let Some((url, _)) = self.pending_load.take() {
                    self.load(&url)?;
                }
            } else if Instant::now() >= *deadline {
                bail!("libmpv renderer startup timed out");
            } else {
                return Ok(None);
            }
        }
        let mut buffer = [0; 8192];
        for _ in 0..4 {
            match self.ipc.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => self.events.receive(&buffer[..count]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }
        #[cfg(windows)]
        self.ipc.flush_pending()?;
        if let Some(reporter) = &self.reporter {
            reporter.sample(self.events.state)?;
        }
        let status = self.child.try_wait()?;
        if let Some(frames) = &mut self.frames {
            // The helper can exit before the reader has validated the last frame.
            if !frames.poll_finished()? {
                return Ok(None);
            }
            if let Some(status) = status
                && !status.success()
            {
                bail!("libmpv renderer exited with {status}");
            }
        }
        Ok(status.map(|status| status.success()))
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        // Closing the inherited socket also tells mpv to quit if the parent exits abruptly.
        #[cfg(unix)]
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
    frame_ready: channel::Sender<()>,
    video_target: Option<VideoTarget>,
    buffer: BufferPreset,
    frame: Option<Arc<RenderImage>>,
    title: Option<String>,
    #[cfg(target_os = "linux")]
    light_title_bar: bool,
    controls_until: Option<Instant>,
    reporter: CurrentReporter,
    commands: Option<(Arc<PlaybackOwner>, Receiver<OwnerCommand>)>,
    episode_buttons: Option<EpisodeButtons>,
    switching_episode: bool,
    resume_after_rejection: bool,
    episode_start: Option<Instant>,
    episode_error: bool,
    state: PlaybackState,
    focus: FocusHandle,
    control_buttons: [FocusHandle; 7],
    track_buttons: [FocusHandle; 2],
    tracks: Rc<[Track]>,
    track_menu: Option<TrackMenu>,
    track_scroll: ScrollHandle,
    slider_bounds: [Rc<Cell<Bounds<Pixels>>>; 2],
    drag: Option<(Slider, f64)>,
    status: Option<&'static str>,
    recovery_action: Option<RecoveryAction>,
    recovery_requested: bool,
    recovery_focus: FocusHandle,
    russian: bool,
    failed: Rc<Cell<bool>>,
    _poll: Task<()>,
    #[cfg(target_os = "linux")]
    _resize: Subscription,
}

impl Player {
    fn new(
        url: &Url,
        helper: Option<PathBuf>,
        reporter: CurrentReporter,
        commands: Option<(Arc<PlaybackOwner>, Receiver<OwnerCommand>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
        failed: Rc<Cell<bool>>,
    ) -> Self {
        let buffer =
            BufferPreset::from_name(std::env::var("TORRPLAY_BUFFER_PRESET").ok().as_deref());
        let title = std::env::var("TORRPLAY_PLAYBACK_TITLE")
            .ok()
            .filter(|title| !title.is_empty());
        #[cfg(target_os = "linux")]
        let light_title_bar =
            std::env::var_os("TORRPLAY_TITLE_BAR_THEME").is_some_and(|theme| theme == "light");
        let russian = sys_locale::get_locale().is_some_and(|locale| locale.starts_with("ru"));
        let mut video_target = None;
        let (frame_ready, frame_notifications) = channel::bounded(1);
        let poll_interval = if helper.is_some() {
            SURFACE_IDLE_POLL_INTERVAL
        } else {
            POLL_INTERVAL
        };
        #[cfg(target_os = "linux")]
        let target = VideoTarget::new(helper, window);
        #[cfg(not(target_os = "linux"))]
        let target = helper
            .context("missing libmpv surface helper")
            .map(VideoTarget::Surface);
        let playback = target
            .and_then(|target| {
                let target = video_target.insert(target);
                let state = PlaybackState::default();
                Playback::start(
                    target,
                    url,
                    reporter.borrow().clone(),
                    state.volume,
                    state.muted,
                    buffer,
                    &frame_ready,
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
        #[cfg(target_os = "linux")]
        let resize = cx.observe_window_bounds(window, |player, window, cx| {
            player.layout_video(window, cx);
        });
        let player = cx.entity().downgrade();
        let poll = window.spawn(cx, async move |cx| {
            loop {
                // IPC, reader completion, and timeouts still need service without frames.
                future::race(
                    async {
                        let _ = frame_notifications.recv().await;
                    },
                    async {
                        Timer::after(poll_interval).await;
                    },
                )
                .await;
                let active =
                    cx.update(|window, cx| player.update(cx, |player, cx| player.poll(window, cx)));
                if !matches!(active, Ok(Ok(true))) {
                    break;
                }
                // A refilled queue must give input and redraws a turn.
                future::yield_now().await;
            }
        });
        let focus = cx.focus_handle();
        focus.focus(window);
        let controls_until = matches!(video_target, Some(VideoTarget::Surface(_)))
            .then(|| Instant::now() + OVERLAY_TIMEOUT);
        Self {
            playback,
            frame_ready,
            video_target,
            buffer,
            frame: None,
            title,
            #[cfg(target_os = "linux")]
            light_title_bar,
            controls_until,
            reporter,
            commands,
            episode_buttons: None,
            switching_episode: false,
            resume_after_rejection: false,
            episode_start: None,
            episode_error: false,
            recovery_action: None,
            recovery_requested: false,
            recovery_focus: cx.focus_handle(),
            state: PlaybackState::default(),
            focus,
            control_buttons: std::array::from_fn(|_| cx.focus_handle()),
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
            #[cfg(target_os = "linux")]
            _resize: resize,
        }
    }

    fn poll(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.hold_controls()
            && self
                .controls_until
                .is_some_and(|until| Instant::now() >= until)
        {
            self.controls_until = None;
            // A hidden track button no longer receives or propagates key events.
            if self.has_control_focus(window) {
                self.focus.focus(window);
            }
            cx.notify();
        }
        if let Some(command) = self.commands.as_ref().and_then(|(owner, commands)| {
            if owner.closed.load(Ordering::Acquire) {
                return None;
            }
            commands.try_recv().ok()
        }) {
            match command {
                OwnerCommand::Buttons(buttons) => self.episode_buttons = Some(buttons),
                OwnerCommand::Load(episode) => self.load_episode(episode, window, cx),
                OwnerCommand::Recovery(action) => {
                    if matches!(action, RecoveryAction::Add) && self.status.is_none() {
                        self.failed.set(true);
                        self.stop_playback(false, cx);
                    }
                    self.recovery_action = Some(action);
                    self.recovery_requested = false;
                    self.recovery_focus.focus(window);
                }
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
                if let Some(frame) = playback.frames.as_ref().and_then(SurfaceFrames::take) {
                    #[cfg(windows)]
                    if self.frame.is_none()
                        && std::env::var_os("TORRPLAYER_DIAGNOSTICS").as_deref()
                            == Some(std::ffi::OsStr::new("1"))
                    {
                        eprintln!("TorrPlayer received its first video frame");
                    }
                    if let Some(previous) = self.frame.replace(frame) {
                        let _ = window.drop_image(previous);
                    }
                    cx.notify();
                }
                if state != self.state {
                    if self.state.paused && !state.paused || self.state.ended && !state.ended {
                        self.show_controls(cx);
                    }
                    self.state = state;
                    cx.notify();
                }
                if !Rc::ptr_eq(&tracks, &self.tracks) {
                    self.tracks = tracks;
                    if self
                        .track_menu
                        .is_some_and(|menu| !self.track_available(menu.kind))
                    {
                        self.close_track_menu(window, cx);
                    } else if self
                        .focused_track_button(window)
                        .is_some_and(|kind| !self.track_available(kind))
                    {
                        self.focus.focus(window);
                    }
                    cx.notify();
                }
                return true;
            }
            Ok(Some(success)) => {
                self.finish(success, cx);
            }
            Err(error) => {
                eprintln!("could not read playback status: {error:#}");
                self.finish(false, cx);
            }
        }
        self.commands.is_some()
    }

    fn load_episode(&mut self, episode: LoadEpisode, window: &mut Window, cx: &mut Context<Self>) {
        self.recovery_action = None;
        self.failed.set(false);
        self.close_track_menu(window, cx);
        if let Some(frame) = self.frame.take() {
            let _ = window.drop_image(frame);
        }
        self.show_controls(cx);
        self.drag = None;
        self.focus.focus(window);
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
            let target = self
                .video_target
                .as_ref()
                .context("missing video surface")?;
            Playback::start(
                target,
                &url,
                Some(reporter),
                volume,
                muted,
                self.buffer,
                &self.frame_ready,
            )
        });
        match started {
            Ok(playback) => {
                self.playback = Some(playback);
                self.status = None;
                self.failed.set(false);
                self.episode_start = Some(Instant::now() + EPISODE_START_TIMEOUT);
                #[cfg(target_os = "linux")]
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

    fn episode_button(
        &self,
        direction: EpisodeDirection,
        placement: ControlPlacement,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let label = match direction {
            EpisodeDirection::Previous => self.text("Previous episode", "Предыдущая серия"),
            EpisodeDirection::Next => self.text("Next episode", "Следующая серия"),
        };
        self.control_button(
            label,
            ControlIcon::Episode(direction),
            self.episode_enabled(direction),
            placement,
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

    fn request_recovery(&mut self, action: RecoveryAction) {
        if self.recovery_requested {
            return;
        }
        self.recovery_requested = true;
        if let Some(reporter) = self.reporter.borrow().as_ref() {
            let _ = reporter.write(json!({
                "event": action.event(),
                "sequence": reporter.sequence
            }));
        }
    }

    fn finish(&mut self, success: bool, cx: &mut Context<Self>) {
        if !success {
            self.failed.set(true);
            if let Some(reporter) = self.reporter.borrow().as_ref() {
                let _ = reporter.write(json!({"event": "failed", "sequence": reporter.sequence}));
            }
        }
        self.stop_playback(success, cx);
    }

    fn stop_playback(&mut self, success: bool, cx: &mut Context<Self>) {
        self.playback = None;
        self.episode_start = None;
        self.switching_episode = false;
        self.resume_after_rejection = false;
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
    fn surface_mode(&self) -> bool {
        matches!(self.video_target, Some(VideoTarget::Surface(_)))
    }

    fn controls_height(&self) -> f32 {
        if self.surface_mode() {
            CONTROLS_HEIGHT
        } else {
            FALLBACK_CONTROLS_HEIGHT
        }
    }

    fn hold_controls(&self) -> bool {
        self.state.paused
            || self.state.ended
            || self.switching_episode
            || self.episode_error
            || self.track_menu.is_some()
            || self.drag.is_some()
    }

    fn show_controls(&mut self, cx: &mut Context<Self>) {
        if self.surface_mode()
            && self
                .controls_until
                .replace(Instant::now() + OVERLAY_TIMEOUT)
                .is_none()
        {
            cx.notify();
        }
    }

    fn title_overlay(&self, wide: bool) -> Option<Div> {
        if self.title.is_none() && self.episode_buttons.is_none() && !self.episode_error {
            return None;
        }
        let episode = self
            .episode_buttons
            .map(
                |EpisodeButtons { season, number, .. }| match (self.russian, season) {
                    (true, 0) => format!("Спецвыпуски, {number}\u{a0}серия"),
                    (true, _) => format!("{season}\u{a0}сезон, {number}\u{a0}серия"),
                    (false, 0) => format!("Specials, Episode {number}"),
                    (false, _) => format!("Season {season}, Episode {number}"),
                },
            );
        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .w_full()
                .flex()
                .items_start()
                .gap_4()
                .px(px(if wide { 32.0 } else { 16.0 }))
                .pt(px(if wide { 24.0 } else { 16.0 }))
                .pb_10()
                .bg(overlay_gradient(180.0, 0xd9))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .children(self.title.as_ref().map(|title| {
                            div()
                                .truncate()
                                .text_size(px(if wide { 18.0 } else { 15.0 }))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(HERO_TEXT))
                                .child(title.clone())
                        }))
                        .children(episode.map(|label| {
                            div()
                                .truncate()
                                .mt(px(2.0))
                                .text_size(px(13.0))
                                .text_color(rgb(HERO_MUTED))
                                .child(label)
                        })),
                )
                .when(self.episode_error, |header| {
                    header.child(self.episode_alert())
                }),
        )
    }

    fn episode_alert(&self) -> Div {
        div()
            .flex_shrink_0()
            .rounded(px(14.0))
            .bg(rgb(TILE))
            .px_4()
            .py_2()
            .text_sm()
            .text_color(rgb(ARRIVING_TEXT))
            .child(self.text(
                "Could not switch episodes",
                "Не удалось перейти к другой серии",
            ))
    }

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

    fn can_seek(&self) -> bool {
        self.status.is_none()
            && self.state.seekable
            && self.state.duration.is_some()
            && !self.switching_episode
    }

    fn seek_relative(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.can_seek() {
            let seconds = if forward { SEEK_SECONDS } else { -SEEK_SECONDS };
            self.send(json!(["seek", seconds, "relative+exact"]), cx);
        }
    }

    fn seek_button(
        &self,
        forward: bool,
        placement: ControlPlacement,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let label = if forward {
            self.text("Forward 10 seconds", "На 10\u{a0}секунд вперёд")
        } else {
            self.text("Back 10 seconds", "На 10\u{a0}секунд назад")
        };
        self.control_button(
            label,
            ControlIcon::Seek { forward },
            self.can_seek(),
            placement,
            move |player, _, cx| player.seek_relative(forward, cx),
            cx,
        )
    }

    fn transport(
        &self,
        placement: ControlPlacement,
        play_label: &'static str,
        play_icon: ControlIcon,
        cx: &Context<Self>,
    ) -> Div {
        let gap = match placement {
            ControlPlacement::Center(sizing) => sizing.gap,
            ControlPlacement::Bar => 4.0,
        };
        div()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(gap))
            .when(self.episode_buttons.is_some(), |row| {
                row.child(self.episode_button(EpisodeDirection::Previous, placement, cx))
            })
            .child(self.seek_button(false, placement, cx))
            .child(self.control_button(
                play_label,
                play_icon,
                !self.switching_episode,
                placement,
                |player, _, cx| player.toggle_play(cx),
                cx,
            ))
            .child(self.seek_button(true, placement, cx))
            .when(self.episode_buttons.is_some(), |row| {
                row.child(self.episode_button(EpisodeDirection::Next, placement, cx))
            })
    }

    fn set_slider(&mut self, slider: Slider, fraction: f64, cx: &mut Context<Self>) {
        match slider {
            Slider::Seek => {
                if let Some(duration) = self.state.duration.filter(|_| self.can_seek()) {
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
            self.show_controls(cx);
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
            ACCENT
        } else {
            HERO_TEXT
        });
        let fraction = fraction.clamp(0.0, 1.0) as f32;
        div()
            .id(label)
            .relative()
            .flex()
            .items_center()
            .h(px(SLIDER_HEIGHT))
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
                    .h(px(6.0))
                    .rounded_full()
                    .bg(rgba((HERO_TEXT << 8) | 0x40))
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
                                .top(px(-5.0))
                                .left(gpui::relative(fraction))
                                .ml(px(-8.0))
                                .size(px(16.0))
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
    Seek { forward: bool },
    Episode(EpisodeDirection),
    Volume { muted: bool },
    Fullscreen { active: bool },
    Audio,
    Subtitles,
}

#[derive(Clone, Copy)]
enum ControlPlacement {
    Bar,
    Center(TransportSizing),
}

#[derive(Clone, Copy)]
struct TransportSizing {
    side: f32,
    play: f32,
    icon: f32,
    gap: f32,
}

impl TransportSizing {
    fn new(width: f32, height: f32) -> Self {
        // Match the built-in player's container-relative dimensions.
        Self {
            side: (width * 0.07).min(height * 0.13).clamp(44.0, 56.0),
            play: (width * 0.09).min(height * 0.165).clamp(56.0, 72.0),
            icon: (width * 0.04).min(height * 0.07).clamp(24.0, 32.0),
            gap: (width * 0.024).min(height * 0.043).clamp(6.0, 24.0),
        }
    }
}

impl Player {
    fn control_button(
        &self,
        label: &'static str,
        icon: ControlIcon,
        enabled: bool,
        placement: ControlPlacement,
        action: impl Fn(&mut Player, &mut Window, &mut Context<Player>) + 'static,
        cx: &Context<Player>,
    ) -> impl IntoElement {
        let center = matches!(placement, ControlPlacement::Center(_));
        let primary = center && matches!(icon, ControlIcon::Play | ControlIcon::Pause);
        let (button_side, icon_side) = match placement {
            ControlPlacement::Center(sizing) if primary => (sizing.play, sizing.icon),
            ControlPlacement::Center(sizing) => (sizing.side, sizing.icon),
            ControlPlacement::Bar => (BAR_BUTTON_SIZE, 20.0),
        };
        let focus = self.control_buttons[icon.button_index()]
            .clone()
            .tab_stop(enabled);
        div()
            .id(label)
            .track_focus(&focus)
            .focus(|style| style.border_1().border_color(rgb(FOCUS)))
            .flex()
            .items_center()
            .justify_center()
            .size(px(button_side))
            .flex_shrink_0()
            .rounded(px(12.0))
            .when(center, |button| {
                button
                    .on_mouse_down(MouseButton::Left, stop_video_double_click)
                    .rounded(px(if primary { 20.0 } else { 16.0 }))
                    .bg(if primary {
                        rgb(ACCENT)
                    } else {
                        rgba(0x050c1499)
                    })
            })
            .tooltip(move |_, cx| cx.new(|_| ControlTooltip(label)).into())
            .when(enabled, |button| {
                button
                    .cursor_pointer()
                    .hover(|style| {
                        if center {
                            style.opacity(0.85)
                        } else {
                            style.bg(rgba((HERO_TEXT << 8) | 0x26))
                        }
                    })
                    .on_click(cx.listener(move |player, _, window, cx| {
                        player.show_controls(cx);
                        action(player, window, cx);
                    }))
            })
            .when(!enabled, |button| button.opacity(0.45))
            .child(control_icon(
                icon,
                icon_side,
                if primary { ON_ACCENT } else { HERO_TEXT },
            ))
    }

    fn has_control_focus(&self, window: &Window) -> bool {
        self.control_buttons
            .iter()
            .any(|button| button.is_focused(window))
            || self.focused_track_button(window).is_some()
    }
}

impl ControlIcon {
    fn button_index(self) -> usize {
        match self {
            Self::Episode(EpisodeDirection::Previous) => 0,
            Self::Seek { forward: false } => 1,
            Self::Play | Self::Pause => 2,
            Self::Seek { forward: true } => 3,
            Self::Episode(EpisodeDirection::Next) => 4,
            Self::Volume { .. } => 5,
            Self::Fullscreen { .. } => 6,
            Self::Audio | Self::Subtitles => unreachable!("tracks have separate focus handles"),
        }
    }
}

fn control_icon(icon: ControlIcon, side: f32, color: u32) -> impl IntoElement {
    let scale = side / 24.0;
    let drawing = canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let at = |x, y| {
                let x = if matches!(
                    icon,
                    ControlIcon::Episode(EpisodeDirection::Previous)
                        | ControlIcon::Seek { forward: false }
                ) {
                    24.0 - x
                } else {
                    x
                };
                bounds.origin + point(px(x * scale), px(y * scale))
            };
            let filled = matches!(
                icon,
                ControlIcon::Play | ControlIcon::Pause | ControlIcon::Episode(_)
            );
            let mut shape = if filled {
                PathBuilder::fill()
            } else {
                PathBuilder::stroke(px(2.0 * scale))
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
                ControlIcon::Seek { forward } => {
                    path(&[(20.0, 4.0), (20.0, 8.0), (16.0, 8.0)], false);
                    shape.move_to(at(20.0, 12.0));
                    shape.arc_to(
                        point(px(8.0 * scale), px(8.0 * scale)),
                        px(0.0),
                        true,
                        forward,
                        at(17.4, 6.1),
                    );
                }
                ControlIcon::Episode(_) => {
                    path(&[(5.0, 5.0), (16.0, 12.0), (5.0, 19.0)], true);
                    path(
                        &[(17.0, 5.0), (19.0, 5.0), (19.0, 19.0), (17.0, 19.0)],
                        true,
                    );
                }
                ControlIcon::Play => path(&[(7.0, 4.5), (20.0, 12.0), (7.0, 19.5)], true),
                ControlIcon::Pause => {
                    path(&[(6.0, 4.0), (10.0, 4.0), (10.0, 20.0), (6.0, 20.0)], true);
                    path(
                        &[(14.0, 4.0), (18.0, 4.0), (18.0, 20.0), (14.0, 20.0)],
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
                window.paint_path(path, rgb(color));
            }
        },
    )
    .size(px(side));
    div().relative().size(px(side)).child(drawing).when(
        matches!(icon, ControlIcon::Seek { .. }),
        |icon| {
            icon.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .pt(px(scale))
                    .text_size(px(7.0 * scale))
                    .line_height(px(9.0 * scale))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(color))
                    .child(SEEK_SECONDS.to_string()),
            )
        },
    )
}

struct ControlTooltip(&'static str);

impl Render for ControlTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(rgb(TILE))
            .text_color(rgb(HERO_TEXT))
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

fn overlay_gradient(angle: f32, alpha: u32) -> gpui::Background {
    linear_gradient(
        angle,
        linear_color_stop(rgba(0x050c1400 | alpha), 0.0),
        linear_color_stop(rgba(0x050c1400), 1.0),
    )
}

fn stop_video_double_click(event: &gpui::MouseDownEvent, _: &mut Window, cx: &mut App) {
    if event.click_count == 2 {
        cx.stop_propagation();
    }
}

impl Render for Player {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fullscreen = window.is_fullscreen();
        #[cfg(target_os = "linux")]
        let title_bar_visible = title_bar::visible(window);
        let viewport = window.viewport_size();
        let video_height = f32::from(viewport.height);
        #[cfg(target_os = "linux")]
        let video_height = video_height
            - if title_bar_visible {
                title_bar::HEIGHT
            } else {
                0.0
            };
        let wide = viewport.width >= px(768.0);
        let roomy = wide && video_height >= 360.0;
        let surface = self.surface_mode();
        let bar_height = self.controls_height();
        let bottom_padding = if roomy { 20.0 } else { 8.0 };
        let show_overlays = self.controls_until.is_some() || self.hold_controls();
        if self.status.is_some()
            && (self.focused_track_button(window).is_some()
                || self.control_buttons[1..4]
                    .iter()
                    .any(|button| button.is_focused(window))
                || self.control_buttons[5..]
                    .iter()
                    .any(|button| button.is_focused(window)))
        {
            self.focus.focus(window);
        }
        let state = self.state;
        let shown_position = match (self.drag, state.duration) {
            (Some((Slider::Seek, fraction)), Some(duration)) => duration * fraction,
            _ => state.position,
        };
        let duration_label = state.duration.map_or_else(|| "—".to_owned(), time_label);
        let extra_time_digits = duration_label
            .chars()
            .count()
            .saturating_sub("00:00:00".len());
        let seek_time_width =
            px(SEEK_TIME_WIDTH_MIN_PX + extra_time_digits as f32 * SEEK_TIME_FONT_SIZE);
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
            .gap(px(CONTROL_ROW_GAP))
            .px(px(if wide { 32.0 } else { 16.0 }))
            .h(px(bar_height))
            .flex_shrink_0()
            .bg(rgb(SURFACE))
            .when(surface, |bar| {
                bar.absolute()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .left_0()
                    .bottom_0()
                    .w_full()
                    .justify_end()
                    .pb(px(bottom_padding))
                    .bg(overlay_gradient(0.0, 0xe6))
            })
            .text_color(rgb(HERO_TEXT))
            .text_sm();
        if let Some(status) = self.status {
            bar = bar
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .rounded(px(14.0))
                                .bg(rgb(TILE))
                                .px_4()
                                .py_2()
                                .child(status),
                        )
                        .when_some(self.recovery_action, |row, action| {
                            let label = match action {
                                RecoveryAction::Retry => self.text("Retry", "Повторить"),
                                RecoveryAction::Add => self.text("Add", "Добавить"),
                            };
                            row.child(
                                div()
                                    .id("playback-recovery")
                                    .rounded(px(12.0))
                                    .bg(rgb(ACCENT))
                                    .text_color(rgb(ON_ACCENT))
                                    .px_4()
                                    .py_2()
                                    .cursor_pointer()
                                    .track_focus(&self.recovery_focus.clone().tab_stop(true))
                                    .focus(|style| style.border_1().border_color(rgb(FOCUS)))
                                    .on_click(cx.listener(move |player, _, _, _| {
                                        player.request_recovery(action);
                                    }))
                                    .child(label),
                            )
                        })
                        .when(self.episode_error, |row| row.child(self.episode_alert())),
                )
                .when(self.episode_buttons.is_some(), |bar| {
                    bar.child(
                        div()
                            .flex()
                            .gap_1()
                            .child(self.episode_button(
                                EpisodeDirection::Previous,
                                ControlPlacement::Bar,
                                cx,
                            ))
                            .child(self.episode_button(
                                EpisodeDirection::Next,
                                ControlPlacement::Bar,
                                cx,
                            )),
                    )
                });
        } else {
            bar = bar
                .when(!surface, |bar| {
                    bar.child(self.transport(ControlPlacement::Bar, play_label, play_icon, cx))
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(if wide { 14.0 } else { 10.0 }))
                        .text_size(px(SEEK_TIME_FONT_SIZE))
                        .child(
                            div()
                                .min_w(seek_time_width)
                                .flex_shrink_0()
                                .child(time_label(shown_position)),
                        )
                        .child(
                            div().flex_1().min_w_0().child(
                                self.slider(
                                    Slider::Seek,
                                    self.text("Seek", "Перемотка"),
                                    state
                                        .duration
                                        .map_or(0.0, |duration| shown_position / duration),
                                    self.can_seek(),
                                    cx,
                                ),
                            ),
                        )
                        .child(
                            div()
                                .min_w(seek_time_width)
                                .flex_shrink_0()
                                .text_right()
                                .child(duration_label),
                        ),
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
                    .gap(px(if wide { 8.0 } else { 4.0 }))
                    .child(self.control_button(
                        mute_label,
                        ControlIcon::Volume { muted: state.muted },
                        true,
                        ControlPlacement::Bar,
                        |player, _, cx| player.send(json!(["cycle", "mute"]), cx),
                        cx,
                    ))
                    .child(
                        div()
                            .w(px(if wide { 96.0 } else { 80.0 }))
                            .flex_shrink_0()
                            .child(self.slider(
                                Slider::Volume,
                                self.text("Volume", "Громкость"),
                                shown_volume,
                                true,
                                cx,
                            )),
                    )
                    .when(!surface && self.episode_error, |row| {
                        row.child(self.episode_alert())
                    })
                    .child(div().flex_1())
                    .when(self.track_available(TrackKind::Audio), |row| {
                        row.child(self.track_button(TrackKind::Audio, wide, cx))
                    })
                    .when(self.track_available(TrackKind::Subtitle), |row| {
                        row.child(self.track_button(TrackKind::Subtitle, wide, cx))
                    })
                    .child(self.control_button(
                        fullscreen_label,
                        ControlIcon::Fullscreen { active: fullscreen },
                        true,
                        ControlPlacement::Bar,
                        |_, window, cx| {
                            window.toggle_fullscreen();
                            cx.notify();
                        },
                        cx,
                    )),
            );
        }
        let video = div()
            .relative()
            .flex_1()
            .min_h_0()
            .children(
                self.frame
                    .as_ref()
                    .map(|frame| img(frame.clone()).absolute().inset_0().size_full()),
            )
            .when(surface && self.status.is_none(), |video| {
                video.child(div().absolute().inset_0().on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|player, event: &gpui::MouseDownEvent, window, cx| {
                        player.close_track_menu(window, cx);
                        if event.click_count == 2 {
                            window.toggle_fullscreen();
                            player.show_controls(cx);
                        }
                    }),
                ))
            })
            .when(surface && show_overlays && self.status.is_none(), |video| {
                let sizing = TransportSizing::new(f32::from(viewport.width), video_height);
                // On short windows shift the transport just enough to clear the footer.
                let footer = bottom_padding + BAR_BUTTON_SIZE + SLIDER_HEIGHT + CONTROL_ROW_GAP;
                let bottom_inset = (2.0 * footer + sizing.play - video_height).max(0.0);
                video.children(self.title_overlay(wide)).child(
                    self.transport(ControlPlacement::Center(sizing), play_label, play_icon, cx)
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .bottom(px(bottom_inset)),
                )
            });
        let menu_panel = self
            .track_menu
            .map(|menu| self.track_panel(menu, window, cx));
        let root = div()
            .id("player")
            .relative()
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x000000))
            .on_mouse_move(cx.listener(|player, event: &gpui::MouseMoveEvent, _, cx| {
                player.show_controls(cx);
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
                    let hidden = player.surface_mode()
                        && player.controls_until.is_none()
                        && !player.hold_controls()
                        && player.status.is_none();
                    player.show_controls(cx);
                    let key = event.keystroke.key.as_str();
                    let modifiers = event.keystroke.modifiers;
                    if key == "tab" && !modifiers.control && !modifiers.alt && !modifiers.platform {
                        player.close_track_menu(window, cx);
                        if hidden {
                            window.on_next_frame(move |window, _| {
                                if modifiers.shift {
                                    window.focus_prev();
                                } else {
                                    window.focus_next();
                                }
                            });
                        } else if modifiers.shift {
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
                    if matches!(key, "enter" | "space")
                        && !event.is_held
                        && player.recovery_focus.is_focused(window)
                        && let Some(action) = player.recovery_action
                    {
                        player.request_recovery(action);
                        cx.stop_propagation();
                        return;
                    }
                    if (!event.is_held || !matches!(key, "enter" | "space"))
                        && player.handle_track_key(key, window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                    match key {
                        "enter" | "space" if player.has_control_focus(window) => return,
                        "enter" | "space" if !event.is_held => player.toggle_play(cx),
                        "left" | "up" if player.has_control_focus(window) => window.focus_prev(),
                        "right" | "down" if player.has_control_focus(window) => window.focus_next(),
                        "up" | "down" if player.status.is_none() => {
                            player.control_buttons[ControlIcon::Play.button_index()].focus(window);
                        }
                        "p" if !event.is_held => {
                            player.switch_episode(EpisodeDirection::Previous, cx)
                        }
                        "n" if !event.is_held => player.switch_episode(EpisodeDirection::Next, cx),
                        "left" => player.seek_relative(false, cx),
                        "right" => player.seek_relative(true, cx),
                        "+" | "=" => player.set_slider(
                            Slider::Volume,
                            ((player.state.volume + 5.0) / 100.0).min(1.0),
                            cx,
                        ),
                        "-" => player.set_slider(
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
            );
        #[cfg(target_os = "linux")]
        let root = root.when(title_bar_visible, |root| {
            root.child(title_bar::render(window, self.light_title_bar))
        });
        let root = root
            .child(video.when(!surface && menu_panel.is_some(), |video| {
                video.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|player, _, window, cx| {
                        player.close_track_menu(window, cx);
                    }),
                )
            }))
            .when(
                !surface || show_overlays || self.status.is_some(),
                |player| player.child(bar),
            )
            .children(menu_panel);
        #[cfg(target_os = "linux")]
        let root = root.when(title_bar_visible && !window.is_maximized(), |root| {
            root.children(title_bar::resize_handles())
        });
        root
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn replay_reports_its_first_position_inside_the_periodic_interval() {
        let reporter = super::ProgressReporter::new(0., 0);
        let now = std::time::Instant::now();
        let mut state = super::PlaybackState {
            position: 99.,
            position_known: true,
            seekable: true,
            duration: Some(100.),
            ..Default::default()
        };
        assert_eq!(reporter.sample_event(state, now).unwrap().0, "position");
        state.ended = true;
        assert_eq!(reporter.sample_event(state, now).unwrap().0, "completed");
        state.ended = false;
        state.position = 5.;
        let (event, sample) = reporter.sample_event(state, now).unwrap();
        assert_eq!(event, "position");
        assert_eq!(sample.position, 5.);
        assert!(reporter.sample_event(state, now).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn player_uses_the_launching_editions_desktop_entry() {
        for (edition, entry, launcher) in [
            (
                "client",
                include_str!("../../packaging/linux/org.torrplay.client.player.desktop"),
                "torrplay-client",
            ),
            (
                "application",
                include_str!("../../packaging/linux/org.torrplay.desktop.player.desktop"),
                "torrplay-desktop",
            ),
        ] {
            let id = super::player_desktop_id(Some(edition));
            for field in [
                format!("Icon={id}"),
                format!("StartupWMClass={id}"),
                format!("Exec={launcher}"),
            ] {
                assert!(
                    entry.lines().any(|line| line == field),
                    "{edition}: missing {field}"
                );
            }
        }
        assert_eq!(
            super::player_desktop_id(None),
            "org.torrplay.desktop.player"
        );
    }

    use super::{BufferPreset, TransportSizing, Url, load_command};
    #[cfg(unix)]
    use super::{
        Duration, Instant, OwnedFd, Playback, PlaybackEvents, Stdio, SurfaceFrames, UnixStream,
        channel,
    };
    use serde_json::json;
    #[cfg(target_os = "linux")]
    use std::path::Path;
    #[cfg(unix)]
    use std::{process::Command, thread};

    #[test]
    fn limits_mpv_readahead_for_loopback_streams() {
        for host in [
            "localhost",
            "localhost.",
            "127.0.0.2",
            "[::1]",
            "[::ffff:127.0.0.1]",
        ] {
            let url = Url::parse(&format!("http://{host}:8642/video.webm")).unwrap();
            assert_eq!(
                load_command(&url, BufferPreset::default()),
                json!({
                    "name": "loadfile",
                    "url": url.as_str(),
                    "options": { "cache-secs": "5", "demuxer-max-bytes": "64MiB" },
                }),
                "{host}"
            );
        }

        for host in ["torrplay.example", "192.168.1.42", "[fd00::42]"] {
            let url = Url::parse(&format!("http://{host}:8642/video.webm")).unwrap();
            assert_eq!(
                load_command(&url, BufferPreset::Largest),
                json!(["loadfile", url.as_str()]),
                "{host}"
            );
        }
    }

    #[test]
    fn sends_each_buffer_preset_to_mpv() {
        let url = Url::parse("http://127.0.0.1/video.webm").unwrap();
        for (name, seconds, bytes) in [
            (None, "5", "64MiB"),
            (Some("standard"), "5", "64MiB"),
            (Some("larger"), "10", "96MiB"),
            (Some("largest"), "15", "128MiB"),
            (Some("unknown"), "5", "64MiB"),
        ] {
            let command = load_command(&url, BufferPreset::from_name(name));
            assert_eq!(
                command["options"],
                json!({ "cache-secs": seconds, "demuxer-max-bytes": bytes }),
                "{name:?}"
            );
        }
    }

    #[cfg(unix)]
    const LOAD_AND_SEND_FRAME: &str = r#"
        printf 'R'
        while IFS= read -r message; do
            case "$message" in *'"loadfile"'*) break ;; esac
        done
        printf '\001\000\001\000\001\002\003\377'
    "#;

    #[cfg(unix)]
    fn run_renderer(script: &str) -> anyhow::Result<bool> {
        let (ipc, child_ipc) = UnixStream::pair().unwrap();
        ipc.set_nonblocking(true).unwrap();
        let mut child = Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::from(OwnedFd::from(child_ipc)))
            .stdout(Stdio::piped())
            .spawn()
            .expect("start synthetic renderer");
        #[cfg(target_os = "linux")]
        let pid = child.id();
        let stdout = child.stdout.take().unwrap();
        let (wake, _notifications) = channel::bounded(1);
        let mut playback = Playback {
            child,
            ipc,
            events: PlaybackEvents::default(),
            frames: None,
            pending_load: Some((
                Url::parse("http://127.0.0.1/video.webm").unwrap(),
                Instant::now() + Duration::from_secs(5),
            )),
            buffer: BufferPreset::default(),
            reporter: None,
        };
        playback.frames = Some(SurfaceFrames::start(stdout, wake).unwrap());
        let deadline = Instant::now() + Duration::from_secs(6);
        let result = loop {
            match playback.poll() {
                Ok(None) => {
                    assert!(Instant::now() < deadline, "renderer never finished");
                    thread::sleep(Duration::from_millis(1));
                }
                result => break result.map(|status| status.expect("terminal playback state")),
            }
        };
        drop(playback);
        #[cfg(target_os = "linux")]
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "helper was not reaped"
        );
        result
    }

    #[cfg(unix)]
    #[test]
    fn renderer_exits_successfully_after_a_complete_frame() {
        assert!(run_renderer(LOAD_AND_SEND_FRAME).expect("clean helper exit"));
    }

    #[cfg(unix)]
    #[test]
    fn renderer_fails_before_readiness_even_with_zero_exit_status() {
        for (script, expected) in [
            ("exit 0", "read libmpv renderer readiness"),
            (
                "printf X; exit 0",
                "invalid libmpv renderer readiness marker",
            ),
            (
                "printf X; read -r message",
                "invalid libmpv renderer readiness marker",
            ),
        ] {
            let error = run_renderer(script).expect_err("missing or invalid readiness");
            assert_eq!(error.to_string(), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn renderer_fails_on_a_truncated_frame_after_startup() {
        for (partial, expected) in [
            (r"\001\000", "read the rest of the libmpv frame header"),
            (r"\001\000\001\000\001", "read libmpv frame pixels"),
        ] {
            let script = format!("{LOAD_AND_SEND_FRAME}\nprintf '{partial}'");
            let error = run_renderer(&script).expect_err("truncated frame");
            assert_eq!(error.to_string(), expected);
        }
    }

    #[test]
    fn transport_compacts_when_either_dimension_is_tight() {
        for (width, height) in [(600.0, 680.0), (1100.0, 206.0)] {
            let sizing = TransportSizing::new(width, height);
            assert_eq!((sizing.side, sizing.play, sizing.icon), (44.0, 56.0, 24.0));
            assert!(sizing.gap < 24.0, "gap at {width} × {height}");
        }
    }

    #[test]
    fn transport_stops_growing_on_large_displays() {
        let sizing = TransportSizing::new(1920.0, 1080.0);
        assert_eq!(
            (sizing.side, sizing.play, sizing.icon, sizing.gap),
            (56.0, 72.0, 32.0, 24.0)
        );
    }
}
