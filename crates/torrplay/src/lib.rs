// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The TorrPlay application: the HTTP server of `torrplay-server` over the
//! librqbit engine of `torrplay-engine`, with its startup and shutdown.
//!
//! [`serve`] opens the API before the engine is ready, as the lifecycle
//! requires: until the engine has started, `/readyz` answers `503` and
//! engine operations answer `engine-unavailable`. Both HTTP/1.1 and HTTP/2
//! over cleartext (prior knowledge) are served on the one listener.
//!
//! On shutdown it follows the lifecycle's order: readiness ends and state
//! changes are refused while the listener keeps accepting, streams in
//! progress get the drain period to finish and are then canceled, the
//! listener closes, connections get a moment to finish and are then closed,
//! and the engine stops. A second request to stop skips the waits. The whole
//! sequence is bounded.

use std::collections::HashSet;
use std::ffi::OsString;
use std::future::{Future, IntoFuture};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::serve::ListenerExt;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
pub use torrplay_core::credentials::AllowedHosts;
use torrplay_dlna::description::Device;
use url::Url;

#[cfg(feature = "client")]
mod client;
mod connections;
#[doc(hidden)]
pub mod installer_settings;
mod logging;
mod media_server;
use connections::ClosableListener;
pub use torrplay_core::engine::TransferOwner;
use torrplay_core::id::TorrentId;
use torrplay_core::lifecycle::StorageMode;
use torrplay_core::settings::{
    ADDITIONAL_TRACKER_LIMIT, additional_tracker_key, parse_additional_tracker,
};
pub use torrplay_core::settings::{LogLevel, LogOverride, Overrides};
use torrplay_engine::{EngineConfig, LibrqbitEngine, NetworkConfig, PEER_PORT_DEFAULT};
pub use torrplay_server::Run;
pub use torrplay_server::log_files::{LogFiles, LogWriter};
pub use torrplay_server::{
    ANDROID_MAX_BACKUP_BYTES, BackupCounts, LanBinding, MediaRevocation, MobileFileLists,
    MobileServices, MutationBudget, Platform, lan_router,
};
use torrplay_server::{App, delete_temporary_files};
use torrplay_store::{Contents, Store};

/// The offline help installed beside the Windows CLI.
#[cfg(any(windows, test))]
pub fn windows_help_path(executable: &Path) -> Option<PathBuf> {
    let help = executable.parent()?.join("help").join("index.html");
    help.is_file().then_some(help)
}

/// The default API port, as the contract's server URL documents.
pub const PORT_DEFAULT: u16 = 8642;

/// The API's default address: every interface, dual-stack.
pub const LISTEN_DEFAULT: SocketAddr =
    SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), PORT_DEFAULT);

/// The address the API falls back to where the system has no IPv6.
const FALLBACK_LISTEN: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), PORT_DEFAULT);

/// The environment variable that names the API's address where `--listen`
/// does not.
pub const LISTEN_VARIABLE: &str = "TORRPLAY_LISTEN";

/// The environment variable that adds exact host names and suffix wildcards.
pub const ALLOWED_HOSTS_VARIABLE: &str = "TORRPLAY_ALLOWED_HOSTS";
const ALLOWED_HOST_EXPECTED: &str =
    "a DNS name such as torrplay or a suffix wildcard such as *.home.arpa";

/// The environment variable that names the download directory where
/// `--download-dir` does not.
pub const DOWNLOAD_DIR_VARIABLE: &str = "TORRPLAY_DOWNLOAD_DIR";

/// The environment variable that chooses the log format where
/// `--log-format` does not.
pub const LOG_FORMAT_VARIABLE: &str = "TORRPLAY_LOG_FORMAT";

/// How long the whole shutdown may take before the process exits anyway.
pub const SHUTDOWN_TIMEOUT_DEFAULT: Duration = Duration::from_secs(30);

/// How long connections may finish once the listener has closed, before they
/// are closed by force. It only has to cover responses already under way, and
/// comes out of the shutdown's limit, as the drain period does. A running
/// handler extends it, up to 5 seconds before the limit, unless shutdown is
/// hurried, when handlers get just this long.
pub const CONNECTION_WAIT_DEFAULT: Duration = Duration::from_secs(2);

/// What the shutdown's limit always leaves for stopping the engine and
/// recording the clean shutdown, once connections are closed however they
/// stand. The longest drain period leaves exactly this.
const SHUTDOWN_FINISH_RESERVE: Duration = Duration::from_secs(5);

/// How often the drain checks whether streams are still in progress.
const DRAIN_POLL: Duration = Duration::from_millis(50);

/// The usage text `--help` prints.
pub const USAGE: &str = "\
Usage: torrplay [OPTIONS]
       torrplay service [OPTIONS]
       torrplay password set [--data-dir <DIR>]
       torrplay password remove [--data-dir <DIR>]
       torrplay backup create [--output <FILE>] [--data-dir <DIR>]
       torrplay backup restore <FILE> [--data-dir <DIR>]
       torrplay mcp [--url <URL>] [--transport stdio|http] [--listen <ADDRESS>]

Streams torrents through the TorrPlay REST API. Authentication is off until a
password is set. `password set` reads a new password from the first line of
standard input, and `password remove` turns authentication off and revokes
every token; both need the application stopped. `backup create` writes the
archive GET /api/v1/backup returns to --output [default:
torrplay-backup-<UTC time>.zip], never over an existing file, and `backup
restore` replaces every record but the credentials with an archive's, as PUT
/api/v1/backup does, checking it whole first; both need the application
stopped, and the next start adds the restored torrents. `mcp` serves a running
application's API to an MCP client: it reaches the application at --url or
TORRPLAY_URL [default: http://127.0.0.1:8642], sends TORRPLAY_TOKEN, an api
access token, as its credential, and speaks on standard input and output, or
with --transport http at /mcp on --listen, a loopback address [default:
127.0.0.1:8643]. `service` runs the application as the Windows service that
the service manager starts, with the TORRPLAY_ settings in
%ProgramData%\\TorrPlay\\torrplay.env and its data in that directory unless
--data-dir names another.

Options:
  --listen <ADDRESS>         The API's address, or TORRPLAY_LISTEN; until a
                             password is set, only local networks may use it
                             [default: [::]:8642, every interface]
  --allowed-host <NAME>      An exact host name or suffix wildcard (e.g. *.home.arpa).
                             Repeat to add to the comma-separated TORRPLAY_ALLOWED_HOSTS
  --peer-port <PORT>         The BitTorrent peer port, or 0 for an OS-assigned port [default: 4240]
  --data-dir <DIR>           Where the torrents database lives, on a local
                             filesystem [default: the platform's data directory]
  --download-dir <DIR>       Where torrents in disk storage keep their files, or
                             TORRPLAY_DOWNLOAD_DIR [default: downloads in the
                             data directory]. Use a directory for TorrPlay alone.
  --log-format <FORMAT>      text or json, or TORRPLAY_LOG_FORMAT [default: text
                             when standard error is a terminal, else json]

These options override a setting for this run only, without storing it:
  --additional-tracker <URL> Replace the saved additional tracker list for this
                             run. Repeat for up to eight distinct URLs. Torrents
                             use them after their metadata verifies they are public.
  --log-level <LEVEL>        error, warn, info, debug, or trace, instead of the
                             log_level setting
  --log-filter <TARGETS>     Per-target levels, as in librqbit=debug,torrplay=info,
                             instead of the log_level setting, for diagnosing the
                             engine
  --no-dht                   Turn DHT off for this run, overriding dht_enabled

The DLNA media server, its name, and the DHT are settings of the API.
  -h, --help                 Print this help
  -V, --version              Print the version
";

/// Binds the API's listener on `listen`, or on [`LISTEN_DEFAULT`] when it is
/// `None`, falling back to `0.0.0.0:8642` where the system has no IPv6. An
/// unspecified IPv6 address is dual-stack on every system, which some leave
/// IPv6-only by default, so IPv4 clients reach it as IPv4-mapped addresses.
pub fn bind_api(listen: Option<SocketAddr>) -> io::Result<TcpListener> {
    let Some(address) = listen else {
        return match bind(LISTEN_DEFAULT) {
            // Another process holding the port holds it on IPv4 too.
            Err(error)
                if !matches!(
                    error.kind(),
                    io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
                ) =>
            {
                tracing::warn!(%error, "no IPv6 listener; the API listens on IPv4 only");
                bind(FALLBACK_LISTEN)
            }
            bound => bound,
        };
    };
    bind(address)
}

fn bind(address: SocketAddr) -> io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(
        Domain::for_address(address),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    if address.is_ipv6() && address.ip().is_unspecified() {
        socket.set_only_v6(false)?;
    }
    // As the standard library's listeners do, so a restart need not wait
    // for the old connections' TIME_WAIT.
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    // Windows needs no SO_EXCLUSIVEADDRUSE here: with no options set, another
    // account cannot bind this port, every address or one, while this socket
    // holds it, even with SO_REUSEADDR. The desktop client relies on that.
    socket.bind(&address.into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}

/// The application's startup configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The API's listen address, or `None` for [`LISTEN_DEFAULT`]; see
    /// [`bind_api`].
    pub listen: Option<SocketAddr>,
    /// Normalized exact host names and suffix wildcards beyond those always allowed.
    pub allowed_hosts: Vec<String>,
    /// The peer listener's port, on every interface, or zero for an OS-assigned port.
    pub peer_port: u16,
    /// Extra announce URLs used for torrents with verified public metadata.
    pub additional_trackers: HashSet<Url>,
    /// The most verbose level TorrPlay's own logs record, overriding the
    /// `log_level` setting; other crates log warnings and errors only.
    pub log_level: Option<LogLevel>,
    /// Per-target levels in `tracing-subscriber`'s `Targets` syntax that
    /// replace the filter a level sets, so other crates can log too,
    /// overriding the `log_level` setting.
    pub log_filter: Option<String>,
    /// The format of the records on standard error, or `None` to leave it
    /// to [`log_format`].
    pub log_format: Option<LogFormat>,
    /// Whether DHT may find peers; `false` overrides the `dht_enabled`
    /// setting.
    pub dht: bool,
    /// The data directory, or `None` for the platform's; see
    /// [`Config::data_dir`].
    pub data_dir: Option<PathBuf>,
    /// The download directory, or `None` for the data directory's; see
    /// [`Config::download_dir`].
    pub download_dir: Option<PathBuf>,
    /// The independent profiler listener's startup settings.
    #[cfg(feature = "heap-profiling")]
    pub profiler: ProfilerSettings,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: None,
            allowed_hosts: Vec::new(),
            peer_port: PEER_PORT_DEFAULT,
            additional_trackers: HashSet::new(),
            log_level: None,
            log_filter: None,
            log_format: None,
            dht: true,
            data_dir: None,
            download_dir: None,
            #[cfg(feature = "heap-profiling")]
            profiler: ProfilerSettings::default(),
        }
    }
}

impl Config {
    /// Sets the listen address from the value of [`LISTEN_VARIABLE`].
    pub fn set_listen_from_variable(&mut self, value: String) -> Result<(), ArgsError> {
        self.listen = Some(value.parse().map_err(|_| ArgsError::InvalidValue {
            option: LISTEN_VARIABLE.to_owned(),
            value,
            reason: "an IP address and port",
        })?);
        Ok(())
    }

    /// Adds the comma-separated value of [`ALLOWED_HOSTS_VARIABLE`]. A blank
    /// value adds nothing. An invalid entry leaves the whole list unchanged.
    pub fn add_allowed_hosts(&mut self, value: &str) -> Result<(), ArgsError> {
        if value.trim().is_empty() {
            return Ok(());
        }
        let names = value
            .split(',')
            .map(str::trim)
            .map(|entry| {
                AllowedHosts::normalize(entry).ok_or_else(|| ArgsError::InvalidValue {
                    option: ALLOWED_HOSTS_VARIABLE.to_owned(),
                    value: entry.to_owned(),
                    reason: ALLOWED_HOST_EXPECTED,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.allowed_hosts.extend(names);
        Ok(())
    }

    /// The data directory: `--data-dir`, or else the platform's data
    /// directory for applications, such as `~/.local/share/torrplay` on
    /// Linux.
    pub fn data_dir(&self) -> anyhow::Result<PathBuf> {
        if let Some(directory) = &self.data_dir {
            return Ok(directory.clone());
        }
        let directory = if cfg!(target_os = "macos") {
            "org.torrplay.desktop"
        } else {
            "torrplay"
        };
        directories::ProjectDirs::from_path(PathBuf::from(directory))
            .map(|directories| directories.data_dir().to_owned())
            .context("no home directory to put the data directory in; pass --data-dir")
    }

    /// Uses the value of [`DOWNLOAD_DIR_VARIABLE`] if a higher-priority
    /// source has not already set the download directory.
    pub fn apply_download_dir_variable(
        &mut self,
        value: Option<OsString>,
    ) -> Result<(), ArgsError> {
        if self.download_dir.is_none()
            && let Some(value) = value
        {
            if value.is_empty() {
                return Err(ArgsError::InvalidValue {
                    option: DOWNLOAD_DIR_VARIABLE.to_owned(),
                    value: String::new(),
                    reason: "a directory",
                });
            }
            self.download_dir = Some(PathBuf::from(value));
        }
        Ok(())
    }

    /// The download directory, where torrents in disk storage keep their
    /// files: `--download-dir`, [`DOWNLOAD_DIR_VARIABLE`], or else
    /// `downloads` in `data_dir`.
    pub fn download_dir(&self, data_dir: &Path) -> PathBuf {
        self.download_dir
            .clone()
            .unwrap_or_else(|| data_dir.join("downloads"))
    }

    /// The settings this command line overrides for the run.
    pub fn overrides(&self) -> Overrides {
        Overrides {
            dht_enabled: (!self.dht).then_some(false),
            additional_trackers: !self.additional_trackers.is_empty(),
            log_level: if self.log_filter.is_some() {
                Some(LogOverride::Custom)
            } else {
                self.log_level.map(LogOverride::Level)
            },
        }
    }

    /// The engine configuration for this configuration, with `folder` as
    /// the session's folder, `download_dir` as the download directory, and
    /// ADR 2's public network configuration.
    pub fn engine_config(&self, folder: &Path, download_dir: &Path) -> EngineConfig {
        let mut network = NetworkConfig::public();
        network.listen.set_port(self.peer_port);
        network.dht = self.dht;
        network
            .additional_trackers
            .clone_from(&self.additional_trackers);
        let mut config = EngineConfig::new(folder.to_path_buf(), network);
        config.download_dir = download_dir.to_path_buf();
        config
    }
}

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    /// Run the application.
    Run(Config),
    /// Run the application as the Windows service the service manager
    /// starts.
    Service(Config),
    /// Change the password of the stopped application whose data directory
    /// the configuration names.
    Password(PasswordChange, Config),
    /// Back up or restore the stopped application whose data directory the
    /// configuration names.
    Backup(BackupAction, Config),
    /// Serve the MCP server of `docs/mcp.md`.
    Mcp(McpConfig),
    /// Print [`USAGE`].
    Help,
    /// Print the version.
    Version,
}

/// The options of `torrplay mcp`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpConfig {
    /// The application's origin, overriding [`URL_VARIABLE`].
    pub url: Option<Url>,
    /// The Streamable HTTP listener's address, with `--transport http`;
    /// `None` serves standard input and output.
    pub http: Option<SocketAddr>,
    /// The most verbose level the server logs, to standard error.
    pub log_level: Option<LogLevel>,
}

/// The environment variable `torrplay mcp` reads the application's origin
/// from.
pub const URL_VARIABLE: &str = "TORRPLAY_URL";

/// The environment variable `torrplay mcp` reads its access token from.
/// There is no option for it, since arguments are visible to every user.
pub const TOKEN_VARIABLE: &str = "TORRPLAY_TOKEN";

/// The application's origin `value`, if it is an HTTP or HTTPS URL without
/// a path, query, or credentials.
pub fn parse_origin(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

fn parse_backup(mut args: impl Iterator<Item = String>) -> Result<Command, ArgsError> {
    let create = match args.next().as_deref() {
        Some("create") => true,
        Some("restore") => false,
        Some("-h" | "--help") => return Ok(Command::Help),
        _ => return Err(ArgsError::BackupUsage),
    };
    let mut config = Config::default();
    let mut file = None;
    while let Some(arg) = args.next() {
        let (option, inline) = match arg.split_once('=') {
            Some((option, value)) if option.starts_with("--") => {
                (option.to_owned(), Some(value.to_owned()))
            }
            _ => (arg, None),
        };
        let mut path = |reason| {
            let value = inline
                .clone()
                .or_else(|| args.next())
                .ok_or_else(|| ArgsError::MissingValue(option.clone()))?;
            if value.is_empty() {
                return Err(ArgsError::InvalidValue {
                    option: option.clone(),
                    value,
                    reason,
                });
            }
            Ok(PathBuf::from(value))
        };
        match option.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--data-dir" => config.data_dir = Some(path("a directory")?),
            "--output" if create && file.is_none() => file = Some(path("a file")?),
            name if !create && file.is_none() && !name.starts_with('-') && !name.is_empty() => {
                file = Some(PathBuf::from(name));
            }
            _ => return Err(ArgsError::BackupUsage),
        }
    }
    let action = if create {
        BackupAction::Create { output: file }
    } else {
        BackupAction::Restore {
            archive: file.ok_or(ArgsError::BackupUsage)?,
        }
    };
    Ok(Command::Backup(action, config))
}

fn parse_mcp(args: impl Iterator<Item = String>) -> Result<Command, ArgsError> {
    let mut config = McpConfig::default();
    let mut http = false;
    let mut listen = None;
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        let (option, inline) = match arg.split_once('=') {
            Some((option, value)) if option.starts_with("--") => {
                (option.to_owned(), Some(value.to_owned()))
            }
            _ => (arg, None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| args.next())
                .ok_or_else(|| ArgsError::MissingValue(option.clone()))
        };
        let invalid = |value: String, reason| ArgsError::InvalidValue {
            option: option.clone(),
            value,
            reason,
        };
        match option.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "--url" => {
                let value = value()?;
                config.url =
                    Some(parse_origin(&value).ok_or_else(|| {
                        invalid(value, "an origin such as http://127.0.0.1:8642")
                    })?);
            }
            "--transport" => match value()?.as_str() {
                "stdio" => http = false,
                "http" => http = true,
                other => return Err(invalid(other.to_owned(), "stdio or http")),
            },
            "--listen" => {
                let value = value()?;
                let address: SocketAddr = value
                    .parse()
                    .map_err(|_| invalid(value.clone(), "a loopback IP address and port"))?;
                if !address.ip().is_loopback() {
                    return Err(invalid(value, "a loopback IP address and port"));
                }
                listen = Some(address);
            }
            "--log-level" => {
                let value = value()?;
                config.log_level =
                    Some(LogLevel::parse(&value.to_ascii_lowercase()).ok_or_else(|| {
                        invalid(value.clone(), "error, warn, info, debug, or trace")
                    })?);
            }
            _ => return Err(ArgsError::Unknown(option)),
        }
    }
    if http {
        config.http = Some(listen.unwrap_or(torrplay_mcp::LISTEN_DEFAULT));
    } else if listen.is_some() {
        return Err(ArgsError::McpListen);
    }
    Ok(Command::Mcp(config))
}

/// What `torrplay backup` does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackupAction {
    /// Write a backup to `output`, or to a file named after the time in the
    /// current directory.
    Create {
        /// The archive to write, which must not exist.
        output: Option<PathBuf>,
    },
    /// Restore the archive at `archive`.
    Restore {
        /// The archive to read.
        archive: PathBuf,
    },
}

/// A change `torrplay password` makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordChange {
    /// Set a new password, read from standard input.
    Set,
    /// Remove the password and revoke every token.
    Remove,
}

/// The format of the log records on standard error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogFormat {
    /// Lines for people, which may change between releases.
    Text,
    /// One JSON object per record, as `docs/observability.md` defines it.
    Json,
}

impl LogFormat {
    /// Reads a format's name.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "text" => Some(Self::Text),
            "json" => Some(Self::Json),
            _ => None,
        }
    }
}

/// The log format: `chosen`, from `--log-format`, or else `variable`, the
/// value of [`LOG_FORMAT_VARIABLE`], or else text when standard error is a
/// `terminal` and JSON otherwise, so a container or a service gets JSON.
pub fn log_format(
    chosen: Option<LogFormat>,
    variable: Option<String>,
    terminal: bool,
) -> Result<LogFormat, ArgsError> {
    if let Some(format) = chosen {
        return Ok(format);
    }
    match variable {
        Some(value) => LogFormat::parse(&value).ok_or(ArgsError::InvalidValue {
            option: LOG_FORMAT_VARIABLE.to_owned(),
            value,
            reason: "text or json",
        }),
        None if terminal => Ok(LogFormat::Text),
        None => Ok(LogFormat::Json),
    }
}

/// A command line the application cannot run with.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ArgsError {
    /// An option the application does not know.
    #[error("unknown option {0}")]
    Unknown(String),
    /// A `password` command other than `set` and `remove`, or an option
    /// it does not take.
    #[error("torrplay password takes set or remove, and only --data-dir")]
    PasswordUsage,
    /// A `backup` command other than `create` and `restore`, or an option or
    /// argument it does not take.
    #[error("torrplay backup takes create with --output or restore with a file, and --data-dir")]
    BackupUsage,
    /// `--listen` for `torrplay mcp` without `--transport http`.
    #[error("torrplay mcp takes --listen only with --transport http")]
    McpListen,
    /// A command after `service`, which takes a run's options only.
    #[error(
        "torrplay service takes the options of a run; password and backup run on their \
         own with the service stopped, and mcp beside it"
    )]
    ServiceUsage,
    /// An option without its value.
    #[error("{0} needs a value")]
    MissingValue(String),
    /// An unsupported URL in the operator's tracker list.
    #[error(
        "--additional-tracker needs an HTTP, HTTPS, or UDP tracker URL with at most 1,024 \
         characters. URLs cannot contain whitespace, usernames, passwords, or fragments. \
         UDP URLs require a nonzero port."
    )]
    AdditionalTrackerUrl,
    /// More distinct tracker URLs than the command accepts.
    #[error("--additional-tracker accepts at most {ADDITIONAL_TRACKER_LIMIT} distinct URLs")]
    AdditionalTrackerLimit,
    /// A value the option cannot take.
    #[error("invalid value {value:?} for {option}: {reason}")]
    InvalidValue {
        /// The option.
        option: String,
        /// The value given.
        value: String,
        /// What the option needs.
        reason: &'static str,
    },
}

/// Parses the command line's arguments, without the program name, with the
/// value of [`LISTEN_VARIABLE`], which `--listen` overrides.
pub fn parse_args(
    args: impl IntoIterator<Item = String>,
    listen_variable: Option<String>,
) -> Result<Command, ArgsError> {
    let mut config = Config::default();
    let mut args = args.into_iter().peekable();
    if args.peek().map(String::as_str) == Some("mcp") {
        args.next();
        return parse_mcp(args);
    }
    if args.peek().map(String::as_str) == Some("backup") {
        args.next();
        return parse_backup(args);
    }
    let service = args.peek().map(String::as_str) == Some("service");
    if service {
        args.next();
        if matches!(
            args.peek().map(String::as_str),
            Some("password" | "backup" | "mcp" | "service")
        ) {
            return Err(ArgsError::ServiceUsage);
        }
    }
    let password = if args.peek().map(String::as_str) == Some("password") {
        args.next();
        match args.next().as_deref() {
            Some("set") => Some(PasswordChange::Set),
            Some("remove") => Some(PasswordChange::Remove),
            Some("-h" | "--help") => return Ok(Command::Help),
            _ => return Err(ArgsError::PasswordUsage),
        }
    } else {
        None
    };
    while let Some(arg) = args.next() {
        let (option, inline) = match arg.split_once('=') {
            Some((option, value)) if option.starts_with("--") => {
                (option.to_owned(), Some(value.to_owned()))
            }
            _ => (arg, None),
        };
        let mut value = || {
            inline
                .clone()
                .or_else(|| args.next())
                .ok_or_else(|| ArgsError::MissingValue(option.clone()))
        };
        let invalid = |value: String, reason| ArgsError::InvalidValue {
            option: option.clone(),
            value,
            reason,
        };
        if password.is_some() && !matches!(option.as_str(), "--data-dir" | "-h" | "--help") {
            return Err(ArgsError::PasswordUsage);
        }
        match option.as_str() {
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "--no-dht" if inline.is_none() => config.dht = false,
            "--listen" => {
                let value = value()?;
                config.listen = Some(
                    value
                        .parse()
                        .map_err(|_| invalid(value.clone(), "an IP address and port"))?,
                );
            }
            "--allowed-host" => {
                let value = value()?;
                let name = AllowedHosts::normalize(&value)
                    .ok_or_else(|| invalid(value, ALLOWED_HOST_EXPECTED))?;
                config.allowed_hosts.push(name);
            }
            "--additional-tracker" => {
                let url =
                    parse_additional_tracker(&value()?).ok_or(ArgsError::AdditionalTrackerUrl)?;
                let key = additional_tracker_key(&url);
                if !config
                    .additional_trackers
                    .iter()
                    .any(|tracker| additional_tracker_key(tracker) == key)
                {
                    config.additional_trackers.insert(url);
                }
                if config.additional_trackers.len() > ADDITIONAL_TRACKER_LIMIT {
                    return Err(ArgsError::AdditionalTrackerLimit);
                }
            }
            "--peer-port" => {
                let value = value()?;
                config.peer_port = value
                    .parse()
                    .map_err(|_| invalid(value, "a port from 0 to 65535"))?;
            }
            "--log-level" => {
                let value = value()?;
                config.log_level =
                    Some(LogLevel::parse(&value.to_ascii_lowercase()).ok_or_else(|| {
                        invalid(value.clone(), "error, warn, info, debug, or trace")
                    })?);
            }
            "--data-dir" => {
                let value = value()?;
                if value.is_empty() {
                    return Err(invalid(value, "a directory"));
                }
                config.data_dir = Some(PathBuf::from(value));
            }
            "--download-dir" => {
                let value = value()?;
                if value.is_empty() {
                    return Err(invalid(value, "a directory"));
                }
                config.download_dir = Some(PathBuf::from(value));
            }
            "--log-format" => {
                let value = value()?;
                config.log_format = Some(
                    LogFormat::parse(&value)
                        .ok_or_else(|| invalid(value.clone(), "text or json"))?,
                );
            }
            "--log-filter" => {
                let value = value()?;
                if value
                    .parse::<tracing_subscriber::filter::Targets>()
                    .is_err()
                {
                    return Err(invalid(value, "targets with levels, as in librqbit=debug"));
                }
                config.log_filter = Some(value);
            }
            _ => return Err(ArgsError::Unknown(option)),
        }
    }
    if let Some(change) = password {
        return Ok(Command::Password(change, config));
    }
    if config.listen.is_none()
        && let Some(value) = listen_variable
    {
        config.set_listen_from_variable(value)?;
    }
    Ok(if service {
        Command::Service(config)
    } else {
        Command::Run(config)
    })
}

/// What [`change_password`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordChanged {
    /// A password was set where none was, turning authentication on.
    Set,
    /// The password was replaced; access tokens keep working.
    Replaced,
    /// The password was removed and every token revoked.
    Removed,
    /// There was no password to remove.
    NoneSet,
}

/// Changes the password of the stopped application whose database is in
/// `data_dir`: sets `password`, the first line of the input, for
/// [`PasswordChange::Set`], or removes it and revokes every token. Fails if
/// the application is running, since it holds the database's lock.
pub async fn change_password(
    data_dir: &Path,
    change: PasswordChange,
    password: Option<String>,
) -> anyhow::Result<PasswordChanged> {
    use torrplay_core::credentials::{PasswordHash, SigningKey, normalize_password};

    let hash = match (change, password) {
        (PasswordChange::Set, Some(password)) => {
            let password = normalize_password(&password)
                .map_err(|error| anyhow::anyhow!("the password is invalid: {error}"))?;
            Some(
                tokio::task::spawn_blocking(move || PasswordHash::new(&password))
                    .await
                    .context("hashing the password")??,
            )
        }
        (PasswordChange::Set, None) => anyhow::bail!("no password was given on standard input"),
        (PasswordChange::Remove, _) => None,
    };
    let opening = data_dir.to_path_buf();
    let (store, contents) = tokio::task::spawn_blocking(move || Store::open(&opening))
        .await
        .context("opening the store")?
        .with_context(|| format!("opening the store in {}", data_dir.display()))?;
    let enabled = contents.credentials.password.is_some();
    let changed = match hash {
        Some(hash) => {
            store
                .set_password(&hash, std::time::SystemTime::now(), false)
                .await?;
            if enabled {
                PasswordChanged::Replaced
            } else {
                PasswordChanged::Set
            }
        }
        None if enabled => {
            store.remove_password(&SigningKey::new()?).await?;
            PasswordChanged::Removed
        }
        None => PasswordChanged::NoneSet,
    };
    store.close().await.context("closing the store")?;
    Ok(changed)
}

/// Writes a backup of the stopped application whose database is in
/// `data_dir` to `output`, or to a file named after `now` in the current
/// directory, returning its path. Fails if the application is running,
/// since it holds the database's lock, or if the file exists; a failure
/// deletes the partly written file.
pub async fn create_backup(
    data_dir: &Path,
    output: Option<&Path>,
    now: std::time::SystemTime,
) -> anyhow::Result<(PathBuf, BackupCounts)> {
    // Opening the store would create an empty database.
    let database = data_dir.join(torrplay_store::FILE_NAME);
    anyhow::ensure!(
        database.try_exists().unwrap_or(true),
        "{} holds no database to back up",
        data_dir.display()
    );
    let output = output.map_or_else(
        || PathBuf::from(torrplay_server::backup_file_name(now)),
        Path::to_path_buf,
    );
    let (store, _) = open_store(data_dir).await?;
    let file = std::fs::File::create_new(&output)
        .with_context(|| format!("creating {}", output.display()));
    let written = match file {
        Ok(file) => {
            let written = torrplay_server::create_backup(&store, file, now).await;
            if written.is_err() {
                // The file was created above, so it is this backup's.
                let _ = std::fs::remove_file(&output);
            }
            written.map_err(anyhow::Error::from)
        }
        Err(error) => Err(error),
    };
    store.close().await.context("closing the store")?;
    Ok((output, written?))
}

/// Restores the archive at `archive` to the stopped application whose
/// database is in `data_dir`. The application checks the whole archive
/// before replacing the records and keeps its existing credentials.
/// On the next start it attempts to remove orphaned disk data and adds
/// the restored torrents. Fails if the application is running.
pub async fn restore_backup(data_dir: &Path, archive: &Path) -> anyhow::Result<BackupCounts> {
    anyhow::ensure!(archive.is_file(), "{} is not a file", archive.display());
    let (store, contents) = open_store(data_dir).await?;
    let restored = torrplay_server::restore_backup(
        &store,
        &contents,
        archive,
        torrplay_engine::inspect_source,
    )
    .await;
    store.close().await.context("closing the store")?;
    Ok(restored?)
}

async fn open_store(data_dir: &Path) -> anyhow::Result<(Store, Contents)> {
    let opening = data_dir.to_path_buf();
    tokio::task::spawn_blocking(move || Store::open(&opening))
        .await
        .context("opening the store")?
        .with_context(|| format!("opening the store in {}", data_dir.display()))
}

/// How long exiting and a panic wait for queued records to reach the log
/// files.
const LOG_FLUSH_MAX: Duration = Duration::from_secs(2);

/// Changes the level of TorrPlay's own log messages after
/// [`init_logging`], and flushes the log files.
#[derive(Clone)]
pub struct LogControl {
    set_level: Arc<dyn Fn(LogLevel) + Send + Sync>,
    files: Option<Arc<LogWriter>>,
}

impl LogControl {
    /// Records TorrPlay's own messages at `level` and more severe, and
    /// other crates' warnings and errors.
    pub fn set_level(&self, level: LogLevel) {
        (self.set_level)(level);
    }

    /// Waits a bounded time for the records logged so far to reach the log
    /// files, as exiting does.
    pub fn flush(&self) {
        if let Some(files) = &self.files {
            files.flush(LOG_FLUSH_MAX);
        }
    }
}

impl std::fmt::Debug for LogControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LogControl")
    }
}

/// The filter for TorrPlay's own messages at `level` and other crates'
/// warnings and errors.
fn level_filter(level: LogLevel) -> tracing_subscriber::filter::Targets {
    use tracing_subscriber::filter::{LevelFilter, Targets};

    let level = match level {
        LogLevel::Error => LevelFilter::ERROR,
        LogLevel::Warn => LevelFilter::WARN,
        LogLevel::Info => LevelFilter::INFO,
        LogLevel::Debug => LevelFilter::DEBUG,
        LogLevel::Trace => LevelFilter::TRACE,
    };
    [
        "torrplay",
        "torrplay_core",
        "torrplay_engine",
        "torrplay_server",
    ]
    .into_iter()
    .fold(
        Targets::new().with_default(LevelFilter::WARN),
        |filter, target| filter.with_target(target, level),
    )
}

/// Records logs to standard error in `format`, and to `files` when they
/// are open: TorrPlay's own at `level` and more severe, other crates'
/// warnings and errors only, unless `filter`, already validated by
/// [`parse_args`], sets every target's level instead. Records carry `run`'s
/// ID and are counted in its counts. A panic is logged as an error and
/// flushed to the files before the process ends. The returned control
/// changes the level later and flushes the files.
pub fn init_logging(
    level: LogLevel,
    filter: Option<&str>,
    format: LogFormat,
    run: &Run,
    files: Option<(LogFiles, LogWriter)>,
) -> LogControl {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::reload;
    use tracing_subscriber::util::SubscriberInitExt;

    let filter = filter
        .and_then(|filter| filter.parse().ok())
        .unwrap_or_else(|| level_filter(level));
    let (filter, handle) = reload::Layer::new(filter);
    let files = files.map(|(files, writer)| (files, Arc::new(writer)));
    let writer = files.as_ref().map(|(_, writer)| Arc::clone(writer));
    let (text, json) = match format {
        LogFormat::Text => (
            Some(tracing_subscriber::fmt::layer().with_writer(std::io::stderr)),
            None,
        ),
        LogFormat::Json => (None, Some(std::io::stderr as fn() -> io::Stderr)),
    };
    let records =
        (json.is_some() || files.is_some()).then(|| logging::JsonLayer::new(run.id(), json, files));
    tracing_subscriber::registry()
        .with(text)
        .with(records)
        .with(logging::CountingLayer(run.log_records()))
        .with(filter)
        .init();
    if let Some(writer) = &writer {
        let writer = Arc::clone(writer);
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            tracing::error!(panic = %info, "the application panicked");
            writer.flush(LOG_FLUSH_MAX);
            previous(info);
        }));
    }
    LogControl {
        set_level: Arc::new(move |level| {
            if let Err(error) = handle.reload(level_filter(level)) {
                tracing::warn!(%error, "the log level could not be changed");
            }
        }),
        files: writer,
    }
}

/// The bounds of the shutdown sequence.
#[derive(Clone, Copy, Debug)]
pub struct ShutdownTimings {
    /// How long streams in progress may continue, for tests; `None` takes
    /// the drain period setting.
    pub drain: Option<Duration>,
    /// How long connections may finish once the listener has closed; longer
    /// while a handler runs, within what `timeout` leaves. A hurried shutdown
    /// gives running handlers just this long.
    pub connection_wait: Duration,
    /// How long the whole sequence may take.
    pub timeout: Duration,
}

impl Default for ShutdownTimings {
    fn default() -> Self {
        Self {
            drain: None,
            connection_wait: CONNECTION_WAIT_DEFAULT,
            timeout: SHUTDOWN_TIMEOUT_DEFAULT,
        }
    }
}

/// What [`serve`] serves beyond the store's contents.
#[derive(Clone, Debug, Default)]
pub struct ServeOptions {
    /// Access policy for an embedded application on a shared loopback interface.
    pub private_api: Option<Arc<dyn PrivateApi>>,
    /// The host names requests may give beyond those always allowed.
    pub allowed_hosts: AllowedHosts,
    /// The settings the command line overrides for the run.
    pub overrides: Overrides,
    /// Sets the level of the application's own logs to the `log_level`
    /// setting while no override sets it; `None` leaves logging alone, as
    /// tests do.
    pub log: Option<LogControl>,
    /// The process run, whose ID the system resource and log records give.
    pub run: Run,
    /// The log files the log records are read from, if they are written.
    pub log_files: Option<LogFiles>,
    /// Stops profiling when the application begins normal or error teardown.
    #[cfg(feature = "heap-profiling")]
    pub profiler_stop: Option<tokio_util::sync::CancellationToken>,
}

/// Live records for the embedded shell, scoped to one backend lifetime.
pub type PrivateApp = App<LibrqbitEngine>;

/// A private shell installs its access checks before the listener serves
/// any requests. Private listeners never advertise a DLNA service.
pub trait PrivateApi: std::fmt::Debug + Send + Sync {
    fn platform(&self) -> Platform;
    fn bind_app(&self, app: std::sync::Weak<PrivateApp>);
    fn protect(&self, api: axum::Router) -> axum::Router;
    /// Close any shell-owned listeners and finish admitted writes within
    /// the same shutdown deadline as the private listener and store.
    fn shutdown(&self) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// The requests to stop that [`serve`] follows.
#[derive(Debug)]
pub struct StopRequests<S, H> {
    /// Completes when shutdown should start.
    pub shutdown: S,
    /// Completes when shutdown, once started, should stop waiting for streams
    /// and connections. Running handlers get only the connection wait, so a
    /// peer that stalled partway through a request cannot hold it. It still
    /// stops the engine and records the clean shutdown.
    pub hurry: H,
}

impl<S> StopRequests<S, std::future::Pending<()>> {
    /// Only `shutdown`, with nothing to hurry it.
    pub fn new(shutdown: S) -> Self {
        Self {
            shutdown,
            hurry: std::future::pending(),
        }
    }
}

/// In the failure of [`run_server`] or [`serve`], says the engine never started, as
/// opposed to the application failing after it had.
#[derive(Debug, thiserror::Error)]
#[error("the engine did not start")]
pub struct EngineDidNotStart;

/// How long exiting waits for blocking tasks still running after shutdown: they
/// must not hold the process.
pub const RUNTIME_SHUTDOWN_MAX: Duration = Duration::from_secs(1);

/// Installs the instrumented allocator in each engine-owning executable
/// that explicitly builds with the heap-profiling feature.
#[cfg(feature = "heap-profiling")]
pub use torrplay_profiler::{Allocator as ProfilingAllocator, Settings as ProfilerSettings};

/// What [`start_logging`] hands to [`run_server`].
#[derive(Debug)]
pub struct Startup {
    /// Changes the logs' level, and flushes them before the process ends.
    pub log: LogControl,
    /// The process run.
    pub run: Run,
    #[cfg(feature = "heap-profiling")]
    profiler_stop: tokio_util::sync::CancellationToken,
    /// The log files, if they could be opened.
    pub log_files: Option<LogFiles>,
}

#[cfg(feature = "heap-profiling")]
impl Startup {
    /// Cancel diagnostics as soon as shutdown is requested, before any shell teardown.
    pub fn profiler_stop(&self) -> tokio_util::sync::CancellationToken {
        self.profiler_stop.clone()
    }
}

/// Starts logging for `config` in `format`, to the data directory's log files and
/// standard error, and raises the open file limit, as anything that runs the server
/// does first. Without a data directory, records go to standard error alone, and the
/// failure is logged once logging starts.
pub fn start_logging(config: &Config, format: LogFormat) -> Startup {
    let run = Run::draw();
    let files = config
        .data_dir()
        .and_then(|data_dir| Ok(LogFiles::open(&data_dir.join("logs"))?));
    let (files, files_failed) = match files {
        Ok(files) => (Some(files), None),
        Err(error) => (None, Some(error)),
    };
    let log_files = files.as_ref().map(|(files, _)| files.clone());
    let log = init_logging(
        config.log_level.unwrap_or_default(),
        config.log_filter.as_deref(),
        format,
        &run,
        files,
    );
    if let Some(error) = files_failed {
        tracing::warn!(
            error = %format!("{error:#}"),
            "the log files could not be opened; logs go to standard error only"
        );
    }
    match torrplay_engine::raise_open_file_limit() {
        Ok(limit) => tracing::info!(limit, "open file limit"),
        Err(error) => tracing::warn!(
            error = %format!("{error:#}"),
            "the open file limit could not be raised; busy torrents may exhaust it"
        ),
    }
    Startup {
        #[cfg(feature = "heap-profiling")]
        profiler_stop: tokio_util::sync::CancellationToken::new(),
        log,
        run,
        log_files,
    }
}

/// The termination signals an application handles.
struct Signals {
    #[cfg(unix)]
    terminate: io::Result<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    interrupt: io::Result<tokio::signal::unix::Signal>,
    #[cfg(not(unix))]
    interrupt: io::Result<tokio::signal::windows::CtrlC>,
}

impl Signals {
    fn install() -> Self {
        #[cfg(unix)]
        let signals = {
            use tokio::signal::unix::{SignalKind, signal};
            let signals = Self {
                terminate: signal(SignalKind::terminate()),
                interrupt: signal(SignalKind::interrupt()),
            };
            if let Err(error) = signals.terminate.as_ref().and(signals.interrupt.as_ref()) {
                tracing::warn!(%error, "a termination signal cannot be handled");
            }
            signals
        };
        #[cfg(not(unix))]
        let signals = {
            let signals = Self {
                interrupt: tokio::signal::windows::ctrl_c(),
            };
            if let Err(error) = &signals.interrupt {
                tracing::warn!(%error, "Ctrl+C cannot be handled");
            }
            signals
        };
        signals
    }

    /// Waits for the next signal; forever if none can be handled.
    async fn recv(&mut self) {
        #[cfg(unix)]
        match (&mut self.terminate, &mut self.interrupt) {
            (Ok(terminate), Ok(interrupt)) => {
                tokio::select! {
                    _ = terminate.recv() => {}
                    _ = interrupt.recv() => {}
                }
            }
            (Ok(signal), Err(_)) | (Err(_), Ok(signal)) => {
                signal.recv().await;
            }
            (Err(_), Err(_)) => std::future::pending().await,
        }
        #[cfg(not(unix))]
        match &mut self.interrupt {
            Ok(interrupt) => {
                interrupt.recv().await;
            }
            Err(_) => std::future::pending().await,
        }
    }
}

/// SIGTERM, SIGINT, or Ctrl+C on Windows as requests to stop: the first
/// starts shutdown, and the next hurries it, so a user need not wait for a
/// stream nobody is watching, and the store still records a clean shutdown,
/// which ending the process would not. The handlers are installed when this
/// is called, not when the futures are first polled, so a signal that arrives
/// once the API listens shuts down gracefully instead of ending the process.
pub fn termination() -> StopRequests<impl Future<Output = ()>, impl Future<Output = ()>> {
    termination_or(std::future::pending())
}

/// [`termination`], with `other` also starting shutdown. A signal after that
/// still hurries it.
pub fn termination_or(
    other: impl Future<Output = ()>,
) -> StopRequests<impl Future<Output = ()>, impl Future<Output = ()>> {
    let mut signals = Signals::install();
    let (handing, handed) = oneshot::channel();
    StopRequests {
        shutdown: async move {
            tokio::select! {
                () = other => {}
                () = signals.recv() => {}
            }
            let _ = handing.send(signals);
        },
        hurry: async move {
            match handed.await {
                Ok(mut signals) => signals.recv().await,
                // Whoever holds the first request stopped listening for it.
                Err(_) => std::future::pending().await,
            }
        },
    }
}

/// Runs the application for `config` until `stop` says so: opens the store in
/// the data directory, binds the API's listener, calls `listening` with its address,
/// and [`serve`]s. The executable and the desktop shell both start this way.
pub async fn run_server(
    config: &Config,
    startup: Startup,
    listening: impl FnOnce(SocketAddr),
    stop: StopRequests<impl Future<Output = ()>, impl Future<Output = ()>>,
) -> anyhow::Result<()> {
    let Startup {
        #[cfg(feature = "heap-profiling")]
        profiler_stop,
        log,
        run,
        log_files,
    } = startup;
    let data_dir = config.data_dir()?;
    let opening = data_dir.clone();
    let (store, contents) = tokio::task::spawn_blocking(move || Store::open(&opening))
        .await
        .context("opening the store")?
        .with_context(|| format!("opening the store in {}", data_dir.display()))?;
    tracing::info!(
        path = %store.path().display(),
        torrents = contents.torrents.len(),
        "the store is open"
    );
    let download_dir = config.download_dir(&data_dir);
    tracing::info!(path = %download_dir.display(), "the download directory");
    // Memory storage writes nothing to the session folder, so it lives only
    // as long as the process; torrents persist in the store.
    let folder = tempfile::tempdir().context("creating the session folder")?;
    let listener = bind_api(config.listen).with_context(|| {
        format!(
            "binding the API listener on {}",
            config.listen.unwrap_or(LISTEN_DEFAULT)
        )
    })?;
    let address = listener.local_addr()?;
    let engine = LibrqbitEngine::new(config.engine_config(folder.path(), &download_dir));
    #[cfg(feature = "heap-profiling")]
    let profiler = {
        let engine = Arc::downgrade(&engine);
        torrplay_profiler::Listener::from_settings(
            config.profiler.clone(),
            profiler_stop.clone(),
            run.id().to_string(),
            env!("CARGO_PKG_VERSION"),
            env!("TORRPLAY_PROFILER_TARGET"),
            Box::new(move || {
                let engine = engine.upgrade()?;
                let stats = engine.diagnostic_cache()?.memory_charges()?;
                Some(torrplay_profiler::ApplicationSnapshot {
                    cache: serde_json::json!({
                        "capacity_bytes": stats.capacity_bytes,
                        "usage_bytes": stats.usage_bytes,
                        "reservation_bytes": stats.reservation_bytes,
                        "heap_bytes": stats.heap_bytes,
                        "mapped_bytes": stats.mapped_bytes,
                        "retained_bytes": stats.retained_bytes,
                        "teardown_bytes": stats.teardown_bytes,
                    }),
                    peer_tables: engine
                        .diagnostic_peer_tables()
                        .map(|tables| serde_json::json!(tables)),
                })
            }),
        )
        .await
        .context("starting the loopback profiler")?
    };
    #[cfg(feature = "heap-profiling")]
    if let Some(listener) = &profiler {
        tracing::info!(address = %listener.address(), "the loopback profiler is listening");
    }
    tracing::info!(%address, "the API is listening");
    listening(address);
    let result = serve(
        listener,
        engine,
        store,
        contents,
        ServeOptions {
            private_api: None,
            allowed_hosts: AllowedHosts::new(config.allowed_hosts.clone()),
            overrides: config.overrides(),
            log: Some(log),
            run,
            log_files,
            #[cfg(feature = "heap-profiling")]
            profiler_stop: profiler.as_ref().map(|_| profiler_stop),
        },
        ShutdownTimings::default(),
        stop,
    )
    .await;
    #[cfg(feature = "heap-profiling")]
    let result = if let Some(profiler) = profiler {
        result.and(
            profiler
                .close()
                .await
                .context("stopping the loopback profiler"),
        )
    } else {
        result
    };
    result
}

/// Serves the API on `listener` over `engine`, which must not be started
/// yet, and `store` with what it held, with `options`, until `stop` asks for
/// shutdown, then shuts down in the lifecycle's order. The DLNA media
/// server is announced while its setting is on, and says goodbye before
/// the listener closes. Connections that have not finished
/// `timings.connection_wait` after that are closed, once no handler is
/// running, too little of `timings.timeout` is left to wait for one, or a
/// hurried shutdown has given the handlers `timings.connection_wait`.
///
/// The stored settings apply at once. The listener serves before the engine
/// starts, and the stored torrents are restored once it has. Fails if the engine cannot start, if restoring or
/// the server fails, or if shutdown takes longer than `timings.timeout`.
pub async fn serve(
    listener: TcpListener,
    engine: Arc<LibrqbitEngine>,
    store: Store,
    contents: Contents,
    options: ServeOptions,
    timings: ShutdownTimings,
    stop: StopRequests<impl Future<Output = ()>, impl Future<Output = ()>>,
) -> anyhow::Result<()> {
    let listen = listener.local_addr()?;
    anyhow::ensure!(
        options.private_api.is_none() || listen.ip().is_loopback(),
        "private API requires loopback"
    );
    let StopRequests { shutdown, hurry } = stop;
    let Contents {
        torrents,
        settings,
        profiles,
        progress,
        titles,
        temporary_progress,
        dismissals,
        credentials,
        media_server_udn,
        clean_shutdown,
    } = contents;
    if !clean_shutdown {
        tracing::warn!(
            "the last run did not shut down cleanly; disk torrents check their data in full"
        );
        engine.distrust_resume_bitfields();
    }
    // Attempt orphan cleanup before adding any torrents, as ADR 9 describes.
    let keep: HashSet<TorrentId> = torrents
        .iter()
        .filter(|torrent| {
            torrent.storage_mode == StorageMode::Disk
                || torrent.configuration.storage_mode() == StorageMode::Disk
        })
        .map(|torrent| torrent.id.clone())
        .collect();
    // Temporary files of backups that a crash left.
    if let Some(directory) = store.path().parent().map(Path::to_path_buf) {
        match tokio::task::spawn_blocking(move || delete_temporary_files(&directory)).await {
            Ok(Ok(deleted)) => {
                for path in deleted {
                    tracing::info!(path = %path.display(), "deleted a backup's temporary file");
                }
            }
            Ok(Err(error)) => {
                tracing::warn!(%error, "backups' temporary files could not be deleted")
            }
            Err(error) => tracing::warn!(%error, "deleting backups' temporary files panicked"),
        }
    }
    let sweeping = engine.clone();
    match tokio::task::spawn_blocking(move || sweeping.sweep_download_dir(&keep)).await {
        Ok(Ok(deleted)) => {
            for path in deleted {
                tracing::info!(path = %path.display(), "deleted orphaned disk data");
            }
        }
        Ok(Err(error)) => tracing::warn!(%error, "the download directory could not be swept"),
        Err(error) => tracing::warn!(%error, "sweeping the download directory panicked"),
    }
    let app = Arc::new(
        with_client(App::new(engine.clone(), store))
            .with_platform(
                options
                    .private_api
                    .as_ref()
                    .map_or(Platform::Standard, |shell| shell.platform()),
            )
            .with_overrides(options.overrides)
            .with_settings(settings)
            .with_viewing(profiles, progress, titles, temporary_progress, dismissals)
            .with_credentials(credentials)
            .with_allowed_hosts(options.allowed_hosts)
            .with_listen_address(listener.local_addr()?)
            .with_run(options.run)
            .with_log_files(options.log_files)
            .with_media_server(Device {
                uuid: media_server_udn.clone(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
            }),
    );
    if let Ok(address) = listener.local_addr()
        && !address.ip().is_loopback()
        && !app.authentication_enabled()
    {
        tracing::warn!(
            %address,
            "authentication is off: anyone on a local network may use the API, and other \
             clients are refused until a password is set"
        );
    }
    // Deletes unwatched temporary torrents until shutdown.
    let mut retention = app.spawn_retention();
    // Saves the progress inferred from DLNA playback until shutdown.
    let mut inference = app.spawn_inference();
    let (stop_media_server, media_server_stopped) = oneshot::channel::<()>();

    let (api, media_server) = if let Some(private) = &options.private_api {
        private.bind_app(Arc::downgrade(&app));
        (
            private.protect(torrplay_server::private_router(app.clone())),
            None,
        )
    } else {
        let notifying = Arc::clone(&app);
        let task = tokio::spawn(media_server::supervise(
            app.media_server_setting(),
            app.discovery_sender(),
            media_server_udn,
            listen,
            media_server_stopped,
            move || {
                let app = Arc::clone(&notifying);
                async move { app.notify_media_server_subscribers().await }
            },
        ));
        (torrplay_server::router(app.clone()), Some(task))
    };
    let (close_listener, listener_closed) = oneshot::channel::<()>();
    let (listener, connections) = ClosableListener::new(listener);
    let mut server = tokio::spawn(
        axum::serve(
            // Connect info knows other listeners' addresses only through this.
            listener.tap_io(|_| {}),
            connections
                .counting_handlers(api)
                .into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            // A dropped sender closes the listener too.
            let _ = listener_closed.await;
        })
        .into_future(),
    );
    let mut shutdown = std::pin::pin!(shutdown);
    // The log level follows its setting unless the command line sets it.
    let logging = options
        .log
        .filter(|_| app.overrides().log_level.is_none())
        .map(|control| tokio::spawn(follow_log_level(app.log_level(), control)));
    // The engine starts with the DHT as the settings and overrides leave it.
    app.apply_dht().await.context("configuring the DHT")?;

    let started = tokio::select! {
        started = engine.start() => started.context(EngineDidNotStart),
        () = &mut shutdown => Ok(()),
        served = &mut server => Err(server_ended(served)),
    };
    // Whether the engine started and the stored torrents were restored, so
    // the application runs until shutdown.
    let ready = match started {
        Ok(()) if engine.playback().is_some() => {
            let count = torrents.len();
            tokio::select! {
                restored = app.restore(torrents) => match restored {
                    Ok(()) => {
                        tracing::info!(torrents = count, "the engine is ready, with the stored torrents");
                        app.resume_transitions();
                        Ok(true)
                    }
                    Err(error) => {
                        Err(anyhow::Error::new(error).context("restoring the stored torrents"))
                    }
                },
                () = &mut shutdown => Ok(false),
                served = &mut server => Err(server_ended(served)),
            }
        }
        other => other.map(|()| false),
    };
    // A canceled restore may leave pre-crash disk bitfields unchecked.
    // Draining the registered subset cannot make the entire library clean.
    let recovered = matches!(ready, Ok(true));
    let result = match ready {
        Ok(true) => {
            tokio::select! {
                () = &mut shutdown => Ok(()),
                served = &mut server => Err(server_ended(served)),
            }
        }
        Ok(false) => Ok(()),
        Err(error) => Err(error),
    };
    #[cfg(feature = "heap-profiling")]
    if let Some(profiler_stop) = options.profiler_stop {
        profiler_stop.cancel();
    }
    if let Err(error) = &result {
        tracing::error!(error = %format!("{error:#}"), "stopping after a failure");
    }

    tracing::info!("shutting down");
    // Only a request to stop ends running without a failure. After a failure,
    // the first request is the one that hurries.
    let shutdown_requested = result.is_ok();
    let mut hurried = std::pin::pin!(async {
        if shutdown_requested {
            hurry.await;
        } else {
            shutdown.await;
        }
        tracing::info!(
            "asked again to stop; streams are canceled and connections closed once running \
             handlers have had a moment"
        );
    });
    let close_by =
        tokio::time::Instant::now() + timings.timeout.saturating_sub(SHUTDOWN_FINISH_RESERVE);
    let sequence = async {
        app.begin_shutdown();
        if let Some(private) = &options.private_api {
            // A detached write may still be reading an upload. Release
            // private request bodies before joining committed operations.
            connections.close();
            private.shutdown().await;
        }
        let shutdown_drain = timings.drain.unwrap_or_else(|| app.shutdown_drain());
        let hurrying = tokio::select! {
            () = drain(&engine, shutdown_drain) => false,
            () = &mut hurried => true,
        };
        engine.cancel_streams()?;
        let _ = stop_media_server.send(());
        if let Some(media_server) = media_server {
            media_server
                .await
                .context("the DLNA media server's task panicked")?;
        }
        let _ = close_listener.send(());
        // Each step that can wait says so first, so a shutdown that runs out
        // of time shows where it stopped.
        if !server.is_finished() {
            tracing::info!("waiting for connections to close");
            // Closing a connection drops the handler running on it, so handlers
            // get to finish first: as long as the limit allows, or for a moment
            // once hurried, as one may be waiting for a peer that has stalled.
            let settled = async {
                let hurried_by_now = hurrying
                    || tokio::select! {
                        () = async {
                            tokio::time::sleep(timings.connection_wait).await;
                            connections.handlers_finished().await;
                        } => false,
                        () = &mut hurried => true,
                    };
                if hurried_by_now {
                    let _ = tokio::time::timeout(
                        timings.connection_wait,
                        connections.handlers_finished(),
                    )
                    .await;
                }
            };
            let finished = tokio::select! {
                served = &mut server => Some(served),
                _ = tokio::time::timeout_at(close_by, settled) => None,
            };
            let served = match finished {
                Some(served) => served,
                None => {
                    let (count, peers) = connections.open();
                    tracing::warn!(
                        connections = count,
                        ?peers,
                        running_handlers = connections.running_handlers(),
                        "closing connections that did not finish"
                    );
                    connections.close();
                    (&mut server).await
                }
            };
            server_result(served)?;
        }
        inference.abort();
        match (&mut inference).await {
            Ok(()) => {}
            Err(error) if error.is_cancelled() => {}
            Err(error) => {
                return Err(anyhow::Error::new(error).context("the inference task panicked"));
            }
        }
        app.settle_lifecycle().await;
        tracing::info!("stopping the engine");
        engine.shutdown().await?;
        if recovered {
            tracing::info!("recording the clean shutdown");
            app.record_clean_shutdown()
                .await
                .context("recording the clean shutdown")?;
        }
        if let Some(logging) = &logging {
            logging.abort();
        }
        retention.abort();
        match (&mut retention).await {
            Ok(()) => {}
            Err(error) if error.is_cancelled() => {}
            Err(error) => {
                return Err(anyhow::Error::new(error).context("the retention task panicked"));
            }
        }
        app.close_store().await.context("closing the store")
    };
    let stopped = tokio::time::timeout(timings.timeout, sequence)
        .await
        .with_context(|| format!("shutdown did not finish within {:?}", timings.timeout))
        .and_then(|stopped| stopped);
    if stopped.is_ok() {
        tracing::info!("stopped");
    }
    result.and(stopped)
}

/// Sets the log level to the setting's value, now and whenever it changes,
/// until the application's state is dropped.
async fn follow_log_level(mut level: tokio::sync::watch::Receiver<LogLevel>, control: LogControl) {
    loop {
        control.set_level(*level.borrow_and_update());
        if level.changed().await.is_err() {
            return;
        }
    }
}

/// Waits until no stream is in progress, for at most `period`.
async fn drain(engine: &LibrqbitEngine, period: Duration) {
    let streams = || {
        engine
            .playback()
            .map(|playback| playback.stats())
            .map_or(0, |stats| stats.readers.saturating_sub(stats.idle_readers))
    };
    let streaming = || streams() > 0;
    let active = streams();
    if active == 0 {
        return;
    }
    // A player left open keeps its stream going, so say why stopping waits.
    tracing::info!(
        streams = active,
        drain_seconds = period.as_secs(),
        "waiting for streams in progress to finish"
    );
    let _ = tokio::time::timeout(period, async {
        while streaming() {
            tokio::time::sleep(DRAIN_POLL).await;
        }
    })
    .await;
}

fn server_result(
    served: Result<std::io::Result<()>, tokio::task::JoinError>,
) -> anyhow::Result<()> {
    served
        .context("the server task panicked")?
        .context("the server failed")
}

fn server_ended(served: Result<std::io::Result<()>, tokio::task::JoinError>) -> anyhow::Error {
    match server_result(served) {
        Ok(()) => anyhow::anyhow!("the server stopped unexpectedly"),
        Err(error) => error,
    }
}

/// Serves the embedded web client, when this build has one.
fn with_client(app: App<LibrqbitEngine>) -> App<LibrqbitEngine> {
    #[cfg(feature = "client")]
    let app = app.with_client_files(client::files());
    app
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_help_is_found_beside_the_cli_in_a_custom_installation() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let install = root.path().join("TorrPlay Média 雪");
        let cli = install.join("torrplay.exe");
        let help = install.join("help").join("index.html");
        assert_eq!(windows_help_path(&cli), None);
        std::fs::create_dir_all(&help)?;
        assert_eq!(windows_help_path(&cli), None);
        std::fs::remove_dir(&help)?;
        std::fs::write(&help, "offline help")?;
        assert_eq!(windows_help_path(&cli), Some(help));
        assert_eq!(windows_help_path(&root.path().join("torrplay.exe")), None);
        Ok(())
    }

    fn parse(args: &[&str]) -> Result<Command, ArgsError> {
        parse_args(args.iter().map(|&arg| arg.to_owned()), None)
    }

    #[test]
    fn the_engines_defaults_are_the_settings_defaults() {
        let engine = EngineConfig::new(PathBuf::new(), NetworkConfig::isolated(Vec::new()));
        let settings = torrplay_core::settings::Settings::DEFAULT;
        assert_eq!(
            (
                engine.piece_wait_timeout,
                engine.idle_reader_timeout,
                engine.torrent_idle_reader_limit,
                engine.idle_reader_limit,
                engine.torrent_peer_limit,
                engine.cache_capacity_bytes,
            ),
            (
                settings.piece_wait_timeout,
                settings.idle_reader_timeout,
                settings.torrent_idle_reader_limit,
                settings.idle_reader_limit,
                settings.torrent_peer_limit,
                settings.cache_capacity_bytes,
            ),
        );
    }

    #[test]
    fn mcp_serves_stdio_unless_http_is_asked_for() {
        assert_eq!(parse(&["mcp"]), Ok(Command::Mcp(McpConfig::default())));
        let Ok(Command::Mcp(config)) = parse(&[
            "mcp",
            "--url=https://torrplay.home.arpa:8443",
            "--transport",
            "http",
            "--listen",
            "[::1]:9000",
            "--log-level",
            "DEBUG",
        ]) else {
            panic!("an mcp command");
        };
        assert_eq!(
            config.url.as_ref().map(Url::as_str),
            Some("https://torrplay.home.arpa:8443/")
        );
        assert_eq!(config.http, Some("[::1]:9000".parse().unwrap()));
        assert_eq!(config.log_level, Some(LogLevel::Debug));
        let Ok(Command::Mcp(config)) = parse(&["mcp", "--transport", "http"]) else {
            panic!("an mcp command");
        };
        assert_eq!(config.http, Some(torrplay_mcp::LISTEN_DEFAULT));
    }

    #[test]
    fn mcp_refuses_what_it_cannot_serve() {
        for args in [
            &["mcp", "--listen", "0.0.0.0:8643", "--transport", "http"][..],
            &["mcp", "--listen", "127.0.0.1:8643"],
            &["mcp", "--transport", "sse"],
            &["mcp", "--url", "ftp://127.0.0.1"],
            &["mcp", "--url", "http://127.0.0.1:8642/api/v1"],
            &["mcp", "--url", "http://user:secret@127.0.0.1:8642"],
            &["mcp", "--token", "atk"],
            &["mcp", "--data-dir", "/tmp"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn service_takes_the_options_of_a_run() {
        let Ok(Command::Service(config)) = parse(&["service", "--data-dir", "/srv/torrplay"])
        else {
            panic!("service with a data directory");
        };
        assert_eq!(config.data_dir.as_deref(), Some(Path::new("/srv/torrplay")));
        assert_eq!(parse(&["service"]), Ok(Command::Service(Config::default())));
        assert_eq!(parse(&["service", "--help"]), Ok(Command::Help));
        assert_eq!(parse(&["service", "--version"]), Ok(Command::Version));
        for command in ["password", "backup", "mcp", "service"] {
            assert_eq!(
                parse(&["service", command]),
                Err(ArgsError::ServiceUsage),
                "{command} is a command of its own"
            );
        }
        assert!(parse(&["service", "--output", "x"]).is_err());
    }

    #[test]
    fn no_arguments_run_with_the_defaults() {
        assert_eq!(parse(&[]), Ok(Command::Run(Config::default())));
        assert_eq!(Config::default().listen, None, "the default address");
        assert_eq!(LISTEN_DEFAULT, "[::]:8642".parse::<SocketAddr>().unwrap());
        assert_eq!(
            Config::default().download_dir(Path::new("/srv/torrplay")),
            Path::new("/srv/torrplay/downloads"),
            "the download directory defaults to one in the data directory"
        );
    }

    #[test]
    fn the_download_directory_uses_the_variable_unless_the_option_is_given() {
        let data_dir = Path::new("data");
        let mut config = Config::default();
        config
            .apply_download_dir_variable(Some("Media Downloads".into()))
            .unwrap();
        assert_eq!(config.download_dir(data_dir), Path::new("Media Downloads"));

        let Ok(Command::Run(mut config)) = parse(&["--download-dir=chosen"]) else {
            panic!("the download directory option parses");
        };
        for value in ["", "Media Downloads"] {
            config
                .apply_download_dir_variable(Some(value.into()))
                .unwrap();
            assert_eq!(config.download_dir(data_dir), Path::new("chosen"));
        }
        assert!(matches!(
            Config::default().apply_download_dir_variable(Some(OsString::new())),
            Err(ArgsError::InvalidValue { option, .. }) if option == DOWNLOAD_DIR_VARIABLE
        ));
    }

    #[test]
    fn the_log_format_follows_the_option_then_the_variable_then_the_terminal() {
        let cases = [
            (Some(LogFormat::Text), Some("json"), false, LogFormat::Text),
            (None, Some("text"), false, LogFormat::Text),
            (None, Some("json"), true, LogFormat::Json),
            (None, None, true, LogFormat::Text),
            (None, None, false, LogFormat::Json),
        ];
        for (chosen, variable, terminal, expected) in cases {
            assert_eq!(
                log_format(chosen, variable.map(str::to_owned), terminal),
                Ok(expected),
                "{chosen:?} {variable:?} {terminal}"
            );
        }
        assert!(matches!(
            log_format(None, Some("yaml".into()), true),
            Err(ArgsError::InvalidValue { option, .. }) if option == LOG_FORMAT_VARIABLE
        ));
        assert!(matches!(
            parse(&["--log-format", "yaml"]),
            Err(ArgsError::InvalidValue { .. })
        ));
    }

    #[test]
    fn options_take_separate_or_inline_values() {
        let Ok(Command::Run(config)) = parse(&[
            "--listen",
            "[::1]:9000",
            "--peer-port=6881",
            "--log-level=debug",
            "--log-filter",
            "librqbit=debug,torrplay_engine=trace",
            "--data-dir=/srv/torrplay",
            "--download-dir",
            "/media/torrplay",
            "--log-format=json",
            "--no-dht",
        ]) else {
            panic!("the options parse");
        };
        assert_eq!(
            config,
            Config {
                listen: Some("[::1]:9000".parse().unwrap()),
                allowed_hosts: Vec::new(),
                peer_port: 6881,
                additional_trackers: HashSet::new(),
                log_level: Some(LogLevel::Debug),
                log_filter: Some("librqbit=debug,torrplay_engine=trace".into()),
                log_format: Some(LogFormat::Json),
                dht: false,
                data_dir: Some("/srv/torrplay".into()),
                download_dir: Some("/media/torrplay".into()),
                #[cfg(feature = "heap-profiling")]
                profiler: ProfilerSettings::default(),
            }
        );
        assert_eq!(
            config.data_dir().unwrap(),
            PathBuf::from("/srv/torrplay"),
            "an explicit data directory is used as given"
        );
        assert_eq!(parse(&["--version"]), Ok(Command::Version));
        assert_eq!(parse(&["--listen=x", "-h"]).ok(), None);
        assert_eq!(parse(&["-h", "--listen=x"]), Ok(Command::Help));
    }

    #[test]
    fn additional_trackers_are_opt_in_and_bounded() {
        let Ok(Command::Run(config)) = parse(&[]) else {
            panic!("default run configuration");
        };
        assert!(config.additional_trackers.is_empty());

        let Ok(Command::Run(config)) = parse(&[
            "--additional-tracker",
            "http://tracker.test/announce",
            "--additional-tracker=http://TRACKER.TEST:80/announce",
            "--additional-tracker",
            "udp://tracker.test:6969/announce",
            "--additional-tracker=udp://TRACKER.TEST:6969/other?x=1",
        ]) else {
            panic!("additional tracker configuration");
        };
        assert_eq!(config.additional_trackers.len(), 2);
        let engine = config.engine_config(Path::new("/session"), Path::new("/downloads"));
        assert_eq!(
            engine.network.additional_trackers,
            config.additional_trackers
        );

        let args = (0..=ADDITIONAL_TRACKER_LIMIT)
            .map(|index| format!("--additional-tracker=http://tracker-{index}.test/announce"));
        assert_eq!(
            parse_args(args, None),
            Err(ArgsError::AdditionalTrackerLimit)
        );
    }

    #[test]
    fn additional_tracker_errors_keep_the_url_out_of_diagnostics() {
        for url in [
            "ftp://tracker.test/announce",
            "udp://tracker.test/announce",
            "udp://tracker.test:0/announce",
            "http://user:secret@tracker.test/announce",
            "https://tracker.test/announce#secret",
            "not-a-url?secret",
        ] {
            assert_eq!(
                parse(&["--additional-tracker", url]),
                Err(ArgsError::AdditionalTrackerUrl),
            );
        }
        assert!(
            !ArgsError::AdditionalTrackerUrl
                .to_string()
                .contains("secret")
        );
    }

    #[test]
    fn the_api_may_listen_on_any_address() {
        for address in ["0.0.0.0:8642", "192.0.2.1:8642", "[::]:8642"] {
            let Ok(Command::Run(config)) = parse(&["--listen", address]) else {
                panic!("{address} parses");
            };
            assert_eq!(config.listen, Some(address.parse::<SocketAddr>().unwrap()));
        }
    }

    #[test]
    fn the_environment_names_the_address_unless_listen_does() {
        let run = |args: &[&str], variable: &str| {
            parse_args(
                args.iter().map(|&arg| arg.to_owned()),
                Some(variable.to_owned()),
            )
        };
        let Ok(Command::Run(config)) = run(&[], "127.0.0.1:9000") else {
            panic!("the variable parses");
        };
        assert_eq!(config.listen, Some("127.0.0.1:9000".parse().unwrap()));
        for variable in ["127.0.0.1:9000", "localhost"] {
            let Ok(Command::Run(config)) = run(&["--listen", "0.0.0.0:9001"], variable) else {
                panic!("the option parses with {variable} in the environment");
            };
            assert_eq!(config.listen, Some("0.0.0.0:9001".parse().unwrap()));
        }
        assert_eq!(
            run(&[], "localhost"),
            Err(ArgsError::InvalidValue {
                option: LISTEN_VARIABLE.to_owned(),
                value: "localhost".into(),
                reason: "an IP address and port",
            })
        );
    }

    /// AUT-11.
    #[tokio::test]
    async fn an_unspecified_ipv6_address_takes_ipv4_clients_too() {
        let listener = match bind_api(Some("[::]:0".parse().unwrap())) {
            Ok(listener) => listener,
            // A system without IPv6 has nothing to check.
            Err(error) => {
                assert!(
                    bind_api(Some("0.0.0.0:0".parse().unwrap())).is_ok(),
                    "IPv4 binds: {error}"
                );
                return;
            }
        };
        let port = listener.local_addr().unwrap().port();
        let (accepted, connected) = tokio::join!(
            listener.accept(),
            tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        );
        connected.unwrap();
        let (_, peer) = accepted.unwrap();
        assert_eq!(
            peer.ip().to_canonical(),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            "an IPv4 client arrives IPv4-mapped"
        );
    }

    #[test]
    fn allowed_hosts_repeat_and_are_normalized() {
        let Ok(Command::Run(config)) = parse(&[
            "--allowed-host",
            "TorrPlay.Home.Arpa.",
            "--allowed-host=*.LAN",
            "--allowed-host=torrplay",
        ]) else {
            panic!("the hosts parse");
        };
        assert_eq!(
            config.allowed_hosts,
            ["torrplay.home.arpa", "*.lan", "torrplay"]
        );
        assert!(matches!(
            parse(&["--allowed-host", "evil example"]),
            Err(ArgsError::InvalidValue { .. })
        ));
    }

    #[test]
    fn allowed_hosts_lists_add_to_the_command_line_and_fail_atomically() {
        let Ok(Command::Run(mut config)) = parse(&["--allowed-host=torrplay"]) else {
            panic!("the command line parses");
        };
        config.add_allowed_hosts(" ").unwrap();
        config.add_allowed_hosts(" NAS.Home.Arpa., *.LAN ").unwrap();
        let names = ["torrplay", "nas.home.arpa", "*.lan"];
        assert_eq!(config.allowed_hosts, names);
        for invalid in ["nas,", ",nas", "nas,,other", "nas,*", "nas:8642"] {
            assert!(matches!(
                config.add_allowed_hosts(invalid),
                Err(ArgsError::InvalidValue { option, .. }) if option == ALLOWED_HOSTS_VARIABLE
            ));
            assert_eq!(config.allowed_hosts, names);
        }
    }

    #[test]
    fn overriding_options_override_their_settings() {
        assert_eq!(Config::default().overrides(), Overrides::default());
        let Ok(Command::Run(config)) = parse(&["--no-dht", "--log-level", "TRACE"]) else {
            panic!("the options parse");
        };
        assert_eq!(
            config.overrides(),
            Overrides {
                dht_enabled: Some(false),
                additional_trackers: false,
                log_level: Some(LogOverride::Level(LogLevel::Trace)),
            }
        );
        let Ok(Command::Run(config)) =
            parse(&["--log-level=warn", "--log-filter", "librqbit=debug"])
        else {
            panic!("the options parse");
        };
        assert_eq!(
            config.overrides().log_level,
            Some(LogOverride::Custom),
            "a filter sets levels per component"
        );
    }

    #[test]
    fn a_log_level_applies_to_torrplay_alone() {
        use tracing::Level;

        let debug = level_filter(LogLevel::Debug);
        assert!(debug.would_enable("torrplay_server::settings", &Level::DEBUG));
        assert!(!debug.would_enable("torrplay_server", &Level::TRACE));
        assert!(!debug.would_enable("librqbit::session", &Level::INFO));
        assert!(debug.would_enable("librqbit::session", &Level::WARN));
        let error = level_filter(LogLevel::Error);
        assert!(!error.would_enable("torrplay_engine", &Level::WARN));
    }

    #[test]
    fn the_media_server_name_is_no_option() {
        assert_eq!(
            parse(&["--dlna-name", "Living room"]),
            Err(ArgsError::Unknown("--dlna-name".into()))
        );
    }

    #[test]
    fn password_commands_take_only_a_data_directory() {
        let Ok(Command::Password(PasswordChange::Set, config)) =
            parse(&["password", "set", "--data-dir", "/srv/torrplay"])
        else {
            panic!("the command parses");
        };
        assert_eq!(config.data_dir, Some("/srv/torrplay".into()));
        assert!(matches!(
            parse(&["password", "remove"]),
            Ok(Command::Password(PasswordChange::Remove, _))
        ));
        assert_eq!(parse(&["password", "--help"]), Ok(Command::Help));
        for args in [
            &["password"][..],
            &["password", "show"],
            &["password", "set", "--listen", "0.0.0.0:80"],
        ] {
            assert_eq!(parse(args), Err(ArgsError::PasswordUsage), "{args:?}");
        }
    }

    #[test]
    fn backup_commands_take_a_file_and_a_data_directory() {
        assert_eq!(
            parse(&["backup", "create", "--data-dir", "/srv/torrplay"]),
            Ok(Command::Backup(
                BackupAction::Create { output: None },
                Config {
                    data_dir: Some("/srv/torrplay".into()),
                    ..Config::default()
                }
            ))
        );
        assert!(matches!(
            parse(&["backup", "create", "--output=saved.zip"]),
            Ok(Command::Backup(BackupAction::Create { output: Some(output) }, _))
                if output == Path::new("saved.zip")
        ));
        assert!(matches!(
            parse(&["backup", "restore", "saved.zip", "--data-dir", "/srv/torrplay"]),
            Ok(Command::Backup(BackupAction::Restore { archive }, _))
                if archive == Path::new("saved.zip")
        ));
        assert_eq!(parse(&["backup", "--help"]), Ok(Command::Help));
        for args in [
            &["backup"][..],
            &["backup", "show"],
            &["backup", "restore"],
            &["backup", "restore", "a.zip", "b.zip"],
            &["backup", "restore", "--output", "a.zip"],
            &["backup", "create", "saved.zip"],
            &["backup", "create", "--listen", "0.0.0.0:80"],
        ] {
            assert_eq!(parse(args), Err(ArgsError::BackupUsage), "{args:?}");
        }
        assert!(matches!(
            parse(&["backup", "create", "--output="]),
            Err(ArgsError::InvalidValue { .. })
        ));
    }

    #[test]
    fn invalid_values_and_unknown_options_are_refused() {
        for args in [
            &["--peer-port", "-1"][..],
            &["--peer-port", "70000"],
            &["--log-level", "loud"],
            &["--log-filter", "librqbit=loud"],
            &["--data-dir="],
            &["--download-dir="],
        ] {
            assert!(
                matches!(parse(args), Err(ArgsError::InvalidValue { .. })),
                "{args:?}"
            );
        }
        assert_eq!(
            parse(&["--peer-port"]),
            Err(ArgsError::MissingValue("--peer-port".into()))
        );
        assert_eq!(
            parse(&["--cache-capacity", "1048576"]),
            Err(ArgsError::Unknown("--cache-capacity".into())),
            "the cache capacity is a setting"
        );
        assert_eq!(
            parse(&["--verbose"]),
            Err(ArgsError::Unknown("--verbose".into()))
        );
    }

    #[test]
    fn the_engine_uses_the_peer_port_on_every_interface() {
        let config = Config {
            peer_port: 6881,
            ..Config::default()
        };
        let engine = config.engine_config(Path::new("/session"), Path::new("/media/torrplay"));
        assert_eq!(engine.download_dir, Path::new("/media/torrplay"));
        assert_eq!(engine.network.listen.port(), 6881);
        assert!(engine.network.listen.ip().is_unspecified());
        assert!(engine.network.dht);
    }

    #[test]
    fn zero_requests_an_os_assigned_peer_port() {
        let Command::Run(config) = parse(&["--peer-port", "0"]).expect("an ephemeral peer port")
        else {
            panic!("torrplay runs");
        };
        let engine = config.engine_config(Path::new("/session"), Path::new("/media/torrplay"));
        assert_eq!(engine.network.listen.port(), 0);
    }
}
