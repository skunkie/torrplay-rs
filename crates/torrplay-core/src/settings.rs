// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The application's settings: the explicitly set values the store keeps,
//! the effective settings they give with the current defaults, their
//! bounds, and merge patches of them.
//!
//! Only explicit values are stored, so a value set to `0` stays distinct
//! from one never set, and a default a later release adds or changes applies
//! wherever the value was never set. [`Explicit::effective`] merges them
//! with [`Settings::DEFAULT`].

use std::time::Duration;

use crate::lifecycle::EntityTag;

/// One setting's name, bounds, and default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    /// The member name in the contract.
    pub name: &'static str,
    /// The least value.
    pub minimum: u64,
    /// The greatest value.
    pub maximum: u64,
    /// The value while unset.
    pub default: u64,
}

/// The piece wait bound, in seconds.
pub const PIECE_WAIT_TIMEOUT_SECONDS: Bounds = Bounds {
    name: "piece_wait_timeout_seconds",
    minimum: 1,
    maximum: 600,
    default: 60,
};
/// The idle timeout, in seconds.
pub const IDLE_READER_TIMEOUT_SECONDS: Bounds = Bounds {
    name: "idle_reader_timeout_seconds",
    minimum: 0,
    maximum: 3600,
    default: 30,
};
/// The idle reader limit per torrent.
pub const TORRENT_IDLE_READER_LIMIT: Bounds = Bounds {
    name: "torrent_idle_reader_limit",
    minimum: 0,
    maximum: 64,
    default: 4,
};
/// The idle reader limit across torrents.
pub const IDLE_READER_LIMIT: Bounds = Bounds {
    name: "idle_reader_limit",
    minimum: 0,
    maximum: 256,
    default: 16,
};
/// The drain period, in seconds, within the 30-second shutdown limit.
pub const SHUTDOWN_DRAIN_SECONDS: Bounds = Bounds {
    name: "shutdown_drain_seconds",
    minimum: 0,
    maximum: 25,
    default: 10,
};
/// The peer limit per torrent.
pub const TORRENT_PEER_LIMIT: Bounds = Bounds {
    name: "torrent_peer_limit",
    minimum: 1,
    maximum: 500,
    default: 50,
};
/// The cache capacity, in bytes: 4 MiB to 64 GiB, 256 MiB by default.
pub const CACHE_CAPACITY_BYTES: Bounds = Bounds {
    name: "cache_capacity_bytes",
    minimum: 4 << 20,
    maximum: 64 << 30,
    default: 256 << 20,
};

/// Seconds before releasing an idle persisted memory torrent. Zero disables release.
pub const MEMORY_TORRENT_IDLE_TIMEOUT_SECONDS: Bounds = Bounds {
    name: "memory_torrent_idle_timeout_seconds",
    minimum: 0,
    maximum: 86_400,
    default: 1_800,
};

/// How long a temporary torrent may go without a content stream before
/// grace or removal, in seconds.
pub const TEMPORARY_TORRENT_IDLE_TIMEOUT_SECONDS: Bounds = Bounds {
    name: "temporary_torrent_idle_timeout_seconds",
    minimum: 60,
    maximum: 86_400,
    default: 600,
};
/// How long an idle temporary torrent stays available for playback.
pub const TEMPORARY_TORRENT_GRACE_SECONDS: Bounds = Bounds {
    name: "temporary_torrent_grace_seconds",
    minimum: 0,
    maximum: 86_400,
    default: 1_800,
};
/// The most temporary torrents the application holds.
pub const TEMPORARY_TORRENT_LIMIT: Bounds = Bounds {
    name: "temporary_torrent_limit",
    minimum: 1,
    maximum: 64,
    default: 16,
};
/// How long a temporary torrent's file keeps its progress after it was last
/// saved, in seconds: a day to a year, 30 days by default.
pub const TEMPORARY_TORRENT_PROGRESS_RETENTION_SECONDS: Bounds = Bounds {
    name: "temporary_torrent_progress_retention_seconds",
    minimum: 86_400,
    maximum: 31_536_000,
    default: 2_592_000,
};

/// The name of the background downloads switch.
pub const BACKGROUND_DOWNLOADS_ENABLED: &str = "background_downloads_enabled";
/// Whether background downloads run while unset.
pub const BACKGROUND_DOWNLOADS_ENABLED_DEFAULT: bool = true;

/// The name of the DLNA media server switch.
pub const DLNA_ENABLED: &str = "dlna_enabled";
/// Whether the DLNA media server runs while unset.
pub const DLNA_ENABLED_DEFAULT: bool = false;

/// The name of the DLNA media server's friendly name.
pub const DLNA_NAME: &str = "dlna_name";
/// The friendly name while unset.
pub const DLNA_NAME_DEFAULT: &str = "TorrPlay";
/// The most characters a friendly name holds; UPnP recommends fewer than
/// 64.
pub const DLNA_NAME_MAX_CHARS: usize = 64;

/// The name of the DHT switch.
pub const DHT_ENABLED: &str = "dht_enabled";
/// Whether torrents use the DHT while unset.
pub const DHT_ENABLED_DEFAULT: bool = true;

/// The name of the log level setting.
pub const LOG_LEVEL: &str = "log_level";

/// The least severe level of the application's own log messages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LogLevel {
    /// Errors only.
    Error,
    /// Warnings and errors.
    Warn,
    /// Informational messages and above; the default.
    #[default]
    Info,
    /// Debugging messages and above.
    Debug,
    /// Everything.
    Trace,
}

impl LogLevel {
    /// Every level, least verbose first.
    pub const ALL: [Self; 5] = [
        Self::Error,
        Self::Warn,
        Self::Info,
        Self::Debug,
        Self::Trace,
    ];

    /// The level's name in the contract and on the command line.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }

    /// The level named `name`, as [`as_str`](Self::as_str) spells it.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.as_str() == name)
    }
}

/// Every numeric setting, in the order representations list them; the
/// other settings follow them.
pub const ALL: [Bounds; 12] = [
    PIECE_WAIT_TIMEOUT_SECONDS,
    IDLE_READER_TIMEOUT_SECONDS,
    TORRENT_IDLE_READER_LIMIT,
    IDLE_READER_LIMIT,
    SHUTDOWN_DRAIN_SECONDS,
    TORRENT_PEER_LIMIT,
    CACHE_CAPACITY_BYTES,
    MEMORY_TORRENT_IDLE_TIMEOUT_SECONDS,
    TEMPORARY_TORRENT_IDLE_TIMEOUT_SECONDS,
    TEMPORARY_TORRENT_GRACE_SECONDS,
    TEMPORARY_TORRENT_LIMIT,
    TEMPORARY_TORRENT_PROGRESS_RETENTION_SECONDS,
];

/// The setting's API member name.
pub const ADDITIONAL_TRACKERS: &str = "additional_trackers";
/// The maximum number of configured extra tracker URLs.
pub const ADDITIONAL_TRACKER_LIMIT: usize = 8;

/// Validates an operator-configured announce URL without exposing it in errors.
pub fn parse_additional_tracker(value: &str) -> Option<url::Url> {
    if value.chars().count() > 1024 || value.chars().any(char::is_whitespace) {
        return None;
    }
    let url = url::Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https" | "udp")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && (url.scheme() != "udp" || url.port().is_some_and(|port| port != 0)))
    .then_some(url)
}

/// The identity of a validated additional tracker for duplicate detection.
/// UDP announces use only the host and port.
pub fn additional_tracker_key(url: &url::Url) -> String {
    if url.scheme() == "udp" {
        url[..url::Position::BeforePath].to_ascii_lowercase()
    } else {
        url.as_str().to_owned()
    }
}

/// The effective settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    /// How long a stream waits for a missing piece, and a peer may hold
    /// requests without delivering.
    pub piece_wait_timeout: Duration,
    /// How long a reader stays idle after its stream ends.
    pub idle_reader_timeout: Duration,
    /// The most idle readers one torrent keeps.
    pub torrent_idle_reader_limit: usize,
    /// The most idle readers all torrents keep together.
    pub idle_reader_limit: usize,
    /// How long streams may continue after a termination signal.
    pub shutdown_drain: Duration,
    /// The most peers one torrent connects to at a time.
    pub torrent_peer_limit: usize,
    /// The global piece cache's capacity.
    pub cache_capacity_bytes: u64,
    /// Idle interval before releasing a persisted memory torrent, or zero to disable.
    pub memory_torrent_idle_timeout: Duration,
    /// How long a temporary torrent may go without a content stream before
    /// grace or removal.
    pub temporary_torrent_idle_timeout: Duration,
    /// How long a temporary torrent stays in grace.
    pub temporary_torrent_grace: Duration,
    /// The most temporary torrents the application holds.
    pub temporary_torrent_limit: usize,
    /// How long a temporary torrent's file keeps its progress after it was
    /// last saved.
    pub temporary_torrent_progress_retention: Duration,
    /// Whether started torrents in disk storage download the pieces they
    /// lack while no reader exists.
    pub background_downloads_enabled: bool,
    /// Whether the DLNA media server announces the library to the local
    /// network.
    pub dlna_enabled: bool,
    /// Whether torrents find peers through the DHT.
    pub dht_enabled: bool,
    /// The least severe level of the application's own log messages.
    pub log_level: LogLevel,
}

impl Settings {
    /// Every setting at its default.
    pub const DEFAULT: Self = Self {
        piece_wait_timeout: Duration::from_secs(PIECE_WAIT_TIMEOUT_SECONDS.default),
        idle_reader_timeout: Duration::from_secs(IDLE_READER_TIMEOUT_SECONDS.default),
        torrent_idle_reader_limit: TORRENT_IDLE_READER_LIMIT.default as usize,
        idle_reader_limit: IDLE_READER_LIMIT.default as usize,
        shutdown_drain: Duration::from_secs(SHUTDOWN_DRAIN_SECONDS.default),
        torrent_peer_limit: TORRENT_PEER_LIMIT.default as usize,
        cache_capacity_bytes: CACHE_CAPACITY_BYTES.default,
        memory_torrent_idle_timeout: Duration::from_secs(
            MEMORY_TORRENT_IDLE_TIMEOUT_SECONDS.default,
        ),
        temporary_torrent_idle_timeout: Duration::from_secs(
            TEMPORARY_TORRENT_IDLE_TIMEOUT_SECONDS.default,
        ),
        temporary_torrent_grace: Duration::from_secs(TEMPORARY_TORRENT_GRACE_SECONDS.default),
        temporary_torrent_limit: TEMPORARY_TORRENT_LIMIT.default as usize,
        temporary_torrent_progress_retention: Duration::from_secs(
            TEMPORARY_TORRENT_PROGRESS_RETENTION_SECONDS.default,
        ),
        background_downloads_enabled: BACKGROUND_DOWNLOADS_ENABLED_DEFAULT,
        dlna_enabled: DLNA_ENABLED_DEFAULT,
        dht_enabled: DHT_ENABLED_DEFAULT,
        log_level: LogLevel::Info,
    };

    /// These settings as the overrides leave them in effect.
    pub fn overridden(self, overrides: &Overrides) -> Self {
        Self {
            dht_enabled: overrides.dht_enabled.unwrap_or(self.dht_enabled),
            log_level: match overrides.log_level {
                Some(LogOverride::Level(level)) => level,
                _ => self.log_level,
            },
            ..self
        }
    }
}

/// The settings command-line options override for one run. They are never
/// stored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Overrides {
    /// `false` while `--no-dht` is given.
    pub dht_enabled: Option<bool>,
    /// Whether `--additional-tracker` replaces the saved list.
    pub additional_trackers: bool,
    /// What `--log-level` or `--log-filter` sets.
    pub log_level: Option<LogOverride>,
}

/// How a command-line option sets the log level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogOverride {
    /// One level for the application's messages.
    Level(LogLevel),
    /// Levels per component, from a filter.
    Custom,
}

/// The explicitly set values: `None` is unset.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Explicit {
    /// [`PIECE_WAIT_TIMEOUT_SECONDS`].
    pub piece_wait_timeout_seconds: Option<u64>,
    /// [`IDLE_READER_TIMEOUT_SECONDS`].
    pub idle_reader_timeout_seconds: Option<u64>,
    /// [`TORRENT_IDLE_READER_LIMIT`].
    pub torrent_idle_reader_limit: Option<u64>,
    /// [`IDLE_READER_LIMIT`].
    pub idle_reader_limit: Option<u64>,
    /// [`SHUTDOWN_DRAIN_SECONDS`].
    pub shutdown_drain_seconds: Option<u64>,
    /// [`TORRENT_PEER_LIMIT`].
    pub torrent_peer_limit: Option<u64>,
    /// [`CACHE_CAPACITY_BYTES`].
    pub cache_capacity_bytes: Option<u64>,
    /// [`MEMORY_TORRENT_IDLE_TIMEOUT_SECONDS`].
    pub memory_torrent_idle_timeout_seconds: Option<u64>,
    /// [`TEMPORARY_TORRENT_IDLE_TIMEOUT_SECONDS`].
    pub temporary_torrent_idle_timeout_seconds: Option<u64>,
    /// [`TEMPORARY_TORRENT_GRACE_SECONDS`].
    pub temporary_torrent_grace_seconds: Option<u64>,
    /// [`TEMPORARY_TORRENT_LIMIT`].
    pub temporary_torrent_limit: Option<u64>,
    /// [`TEMPORARY_TORRENT_PROGRESS_RETENTION_SECONDS`].
    pub temporary_torrent_progress_retention_seconds: Option<u64>,
    /// [`BACKGROUND_DOWNLOADS_ENABLED`].
    pub background_downloads_enabled: Option<bool>,
    /// [`DLNA_ENABLED`].
    pub dlna_enabled: Option<bool>,
    /// [`DLNA_NAME`].
    pub dlna_name: Option<String>,
    /// [`DHT_ENABLED`].
    pub dht_enabled: Option<bool>,
    /// [`ADDITIONAL_TRACKERS`].
    pub additional_trackers: Vec<String>,
    /// [`LOG_LEVEL`].
    pub log_level: Option<LogLevel>,
}

/// A value a setting cannot take, with the setting's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidSetting {
    /// The member name.
    pub name: &'static str,
    /// What the value must be, phrased for an error entry.
    pub detail: String,
}

impl Explicit {
    /// The slot of the numeric setting named `name`, if there is one.
    pub fn slot(&mut self, name: &str) -> Option<&mut Option<u64>> {
        Some(match name {
            "piece_wait_timeout_seconds" => &mut self.piece_wait_timeout_seconds,
            "idle_reader_timeout_seconds" => &mut self.idle_reader_timeout_seconds,
            "torrent_idle_reader_limit" => &mut self.torrent_idle_reader_limit,
            "idle_reader_limit" => &mut self.idle_reader_limit,
            "shutdown_drain_seconds" => &mut self.shutdown_drain_seconds,
            "torrent_peer_limit" => &mut self.torrent_peer_limit,
            "cache_capacity_bytes" => &mut self.cache_capacity_bytes,
            "memory_torrent_idle_timeout_seconds" => &mut self.memory_torrent_idle_timeout_seconds,
            "temporary_torrent_idle_timeout_seconds" => {
                &mut self.temporary_torrent_idle_timeout_seconds
            }
            "temporary_torrent_grace_seconds" => &mut self.temporary_torrent_grace_seconds,
            "temporary_torrent_limit" => &mut self.temporary_torrent_limit,
            "temporary_torrent_progress_retention_seconds" => {
                &mut self.temporary_torrent_progress_retention_seconds
            }
            _ => return None,
        })
    }

    /// Each numeric setting's value, explicit or default, in [`ALL`]'s
    /// order.
    pub fn values(&self) -> [u64; 12] {
        let value = |explicit: Option<u64>, bounds: Bounds| explicit.unwrap_or(bounds.default);
        [
            value(self.piece_wait_timeout_seconds, PIECE_WAIT_TIMEOUT_SECONDS),
            value(
                self.idle_reader_timeout_seconds,
                IDLE_READER_TIMEOUT_SECONDS,
            ),
            value(self.torrent_idle_reader_limit, TORRENT_IDLE_READER_LIMIT),
            value(self.idle_reader_limit, IDLE_READER_LIMIT),
            value(self.shutdown_drain_seconds, SHUTDOWN_DRAIN_SECONDS),
            value(self.torrent_peer_limit, TORRENT_PEER_LIMIT),
            value(self.cache_capacity_bytes, CACHE_CAPACITY_BYTES),
            value(
                self.memory_torrent_idle_timeout_seconds,
                MEMORY_TORRENT_IDLE_TIMEOUT_SECONDS,
            ),
            value(
                self.temporary_torrent_idle_timeout_seconds,
                TEMPORARY_TORRENT_IDLE_TIMEOUT_SECONDS,
            ),
            value(
                self.temporary_torrent_grace_seconds,
                TEMPORARY_TORRENT_GRACE_SECONDS,
            ),
            value(self.temporary_torrent_limit, TEMPORARY_TORRENT_LIMIT),
            value(
                self.temporary_torrent_progress_retention_seconds,
                TEMPORARY_TORRENT_PROGRESS_RETENTION_SECONDS,
            ),
        ]
    }

    /// Checks every value against its bounds and the settings against each
    /// other, and returns the effective settings or every problem found.
    pub fn validate(&self) -> Result<Settings, Vec<InvalidSetting>> {
        let values = self.values();
        let mut invalid: Vec<InvalidSetting> = ALL
            .iter()
            .zip(values)
            .filter(|(bounds, value)| !(bounds.minimum..=bounds.maximum).contains(value))
            .map(|(bounds, _)| InvalidSetting {
                name: bounds.name,
                detail: format!(
                    "Must be an integer from {} to {}.",
                    bounds.minimum, bounds.maximum
                ),
            })
            .collect();
        let [_, _, per_torrent, total, ..] = values;
        if let Some(name) = &self.dlna_name
            && let Err(detail) = check_dlna_name(name)
        {
            invalid.push(InvalidSetting {
                name: DLNA_NAME,
                detail,
            });
        }
        let mut urls = std::collections::HashSet::new();
        if self.additional_trackers.len() > ADDITIONAL_TRACKER_LIMIT
            || self.additional_trackers.iter().any(|value| {
                parse_additional_tracker(value)
                    .is_none_or(|url| !urls.insert(additional_tracker_key(&url)))
            })
        {
            invalid.push(InvalidSetting {
                name: ADDITIONAL_TRACKERS,
                detail: "Must contain at most eight distinct HTTP, HTTPS, or UDP tracker URLs, \
                         each up to 1,024 characters. URLs cannot contain whitespace, usernames, \
                         passwords, or fragments. UDP URLs require a nonzero port and must \
                         differ by host or port."
                    .to_owned(),
            });
        }
        if invalid
            .iter()
            .all(|invalid| matches!(invalid.name, DLNA_NAME | ADDITIONAL_TRACKERS))
            && per_torrent > total
        {
            invalid.push(InvalidSetting {
                name: TORRENT_IDLE_READER_LIMIT.name,
                detail: format!("Must not exceed idle_reader_limit, {total}."),
            });
        }
        if invalid.is_empty() {
            Ok(self.effective())
        } else {
            Err(invalid)
        }
    }

    /// The effective settings: each explicit value, or its default.
    pub fn effective(&self) -> Settings {
        let [
            piece_wait_timeout,
            idle_reader_timeout,
            torrent_idle_reader_limit,
            idle_reader_limit,
            shutdown_drain,
            torrent_peer_limit,
            cache_capacity_bytes,
            memory_torrent_idle_timeout,
            temporary_torrent_idle_timeout,
            temporary_torrent_grace,
            temporary_torrent_limit,
            temporary_torrent_progress_retention,
        ] = self.values();
        // The counts' bounds are far below any usize.
        Settings {
            piece_wait_timeout: Duration::from_secs(piece_wait_timeout),
            idle_reader_timeout: Duration::from_secs(idle_reader_timeout),
            torrent_idle_reader_limit: torrent_idle_reader_limit as usize,
            idle_reader_limit: idle_reader_limit as usize,
            shutdown_drain: Duration::from_secs(shutdown_drain),
            torrent_peer_limit: torrent_peer_limit as usize,
            cache_capacity_bytes,
            memory_torrent_idle_timeout: Duration::from_secs(memory_torrent_idle_timeout),
            temporary_torrent_idle_timeout: Duration::from_secs(temporary_torrent_idle_timeout),
            temporary_torrent_grace: Duration::from_secs(temporary_torrent_grace),
            temporary_torrent_limit: temporary_torrent_limit as usize,
            temporary_torrent_progress_retention: Duration::from_secs(
                temporary_torrent_progress_retention,
            ),
            background_downloads_enabled: self
                .background_downloads_enabled
                .unwrap_or(BACKGROUND_DOWNLOADS_ENABLED_DEFAULT),
            dlna_enabled: self.dlna_enabled.unwrap_or(DLNA_ENABLED_DEFAULT),
            dht_enabled: self.dht_enabled.unwrap_or(DHT_ENABLED_DEFAULT),
            log_level: self.log_level.unwrap_or_default(),
        }
    }

    /// The DLNA media server's friendly name, explicit or default.
    pub fn dlna_name(&self) -> &str {
        self.dlna_name.as_deref().unwrap_or(DLNA_NAME_DEFAULT)
    }
}

/// Checks a friendly name: 1 to 64 characters, none of them C0 controls or
/// DEL, as the contract's pattern says.
fn check_dlna_name(name: &str) -> Result<(), String> {
    let chars = name.chars().count();
    if !(1..=DLNA_NAME_MAX_CHARS).contains(&chars) || name.chars().any(|c| c < ' ' || c == '\u{7f}')
    {
        return Err(format!(
            "Must be 1 to {DLNA_NAME_MAX_CHARS} characters without control characters."
        ));
    }
    Ok(())
}

/// The stored settings: the explicit values and the version their entity
/// tag derives from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    /// The explicit values.
    pub explicit: Explicit,
    /// Starts at 1 and grows with every change.
    pub version: u64,
}

impl Default for Stored {
    fn default() -> Self {
        Self {
            explicit: Explicit::default(),
            version: 1,
        }
    }
}

impl Stored {
    /// The strong entity tag, which changes only when a value changes.
    pub fn etag(&self) -> EntityTag {
        EntityTag::new(self.version.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_values_take_the_defaults_and_explicit_zero_is_kept() {
        assert_eq!(Explicit::default().effective(), Settings::DEFAULT);
        let explicit = Explicit {
            idle_reader_timeout_seconds: Some(0),
            idle_reader_limit: Some(0),
            torrent_idle_reader_limit: Some(0),
            ..Explicit::default()
        };
        let settings = explicit.validate().unwrap();
        assert_eq!(settings.idle_reader_timeout, Duration::ZERO);
        assert_eq!(settings.idle_reader_limit, 0);
        assert_eq!(
            settings.piece_wait_timeout,
            Settings::DEFAULT.piece_wait_timeout
        );
    }

    #[test]
    fn background_downloads_are_on_unless_turned_off() {
        assert!(Explicit::default().effective().background_downloads_enabled);
        let off = Explicit {
            background_downloads_enabled: Some(false),
            ..Explicit::default()
        };
        assert!(!off.validate().unwrap().background_downloads_enabled);
        assert_ne!(off, Explicit::default(), "explicit false is kept");
    }

    #[test]
    fn the_media_server_is_off_unless_turned_on() {
        assert!(!Explicit::default().effective().dlna_enabled);
        let on = Explicit {
            dlna_enabled: Some(true),
            ..Explicit::default()
        };
        assert!(on.validate().unwrap().dlna_enabled);
    }

    #[test]
    fn the_dht_is_on_and_the_name_is_torrplay_unless_set() {
        let defaults = Explicit::default();
        assert!(defaults.effective().dht_enabled);
        assert_eq!(defaults.dlna_name(), "TorrPlay");
        assert_eq!(defaults.effective().log_level, LogLevel::Info);
        let set = Explicit {
            dht_enabled: Some(false),
            dlna_name: Some("Living room".into()),
            log_level: Some(LogLevel::Debug),
            ..Explicit::default()
        };
        let settings = set.validate().unwrap();
        assert!(!settings.dht_enabled);
        assert_eq!(settings.log_level, LogLevel::Debug);
        assert_eq!(set.dlna_name(), "Living room");
    }

    #[test]
    fn friendly_names_are_short_and_printable() {
        let valid = ["T", "Кино в гостиной", &"x".repeat(64), &"ё".repeat(64)];
        for name in valid {
            assert_eq!(check_dlna_name(name), Ok(()), "{name:?}");
        }
        let invalid = [
            "",
            &"x".repeat(65),
            "Living\nroom",
            "Tab\there",
            "Del\u{7f}",
        ];
        for name in invalid {
            let explicit = Explicit {
                dlna_name: Some(name.to_owned()),
                ..Explicit::default()
            };
            let names: Vec<&str> = explicit
                .validate()
                .unwrap_err()
                .iter()
                .map(|invalid| invalid.name)
                .collect();
            assert_eq!(names, ["dlna_name"], "{name:?}");
        }
    }

    #[test]
    fn overrides_win_over_stored_values() {
        let stored = Explicit {
            dht_enabled: Some(true),
            log_level: Some(LogLevel::Warn),
            ..Explicit::default()
        }
        .effective();
        assert_eq!(stored.overridden(&Overrides::default()), stored);
        let overridden = stored.overridden(&Overrides {
            dht_enabled: Some(false),
            additional_trackers: false,
            log_level: Some(LogOverride::Level(LogLevel::Trace)),
        });
        assert!(!overridden.dht_enabled);
        assert_eq!(overridden.log_level, LogLevel::Trace);
        let custom = stored.overridden(&Overrides {
            dht_enabled: None,
            additional_trackers: false,
            log_level: Some(LogOverride::Custom),
        });
        assert_eq!(
            custom.log_level,
            LogLevel::Warn,
            "a filter has no one level"
        );
    }

    #[test]
    fn log_levels_round_trip_their_names() {
        for level in LogLevel::ALL {
            assert_eq!(LogLevel::parse(level.as_str()), Some(level));
        }
        assert_eq!(LogLevel::parse("INFO"), None);
    }

    #[test]
    fn validation_reports_every_value_out_of_bounds() {
        let explicit = Explicit {
            piece_wait_timeout_seconds: Some(0),
            torrent_peer_limit: Some(501),
            shutdown_drain_seconds: Some(25),
            ..Explicit::default()
        };
        let names: Vec<&str> = explicit
            .validate()
            .unwrap_err()
            .iter()
            .map(|invalid| invalid.name)
            .collect();
        assert_eq!(names, ["piece_wait_timeout_seconds", "torrent_peer_limit"]);
    }

    #[test]
    fn the_per_torrent_limit_must_not_exceed_the_total() {
        let explicit = Explicit {
            idle_reader_limit: Some(3),
            ..Explicit::default()
        };
        let invalid = explicit.validate().unwrap_err();
        assert_eq!(
            invalid.len(),
            1,
            "the default per-torrent limit, 4, is too high"
        );
        assert_eq!(invalid[0].name, "torrent_idle_reader_limit");
        assert!(
            Explicit {
                torrent_idle_reader_limit: Some(3),
                ..explicit
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn the_defaults_lie_within_their_bounds() {
        for bounds in ALL {
            assert!(
                (bounds.minimum..=bounds.maximum).contains(&bounds.default),
                "{}",
                bounds.name
            );
        }
        assert!(Explicit::default().validate().is_ok());
    }

    #[test]
    fn every_setting_has_a_slot() {
        let mut explicit = Explicit::default();
        for (n, bounds) in ALL.iter().enumerate() {
            *explicit.slot(bounds.name).unwrap() = Some(n as u64 + 100);
        }
        assert_eq!(
            explicit.values(),
            [100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111]
        );
        assert!(explicit.slot("readahead_bytes").is_none());
    }
}
