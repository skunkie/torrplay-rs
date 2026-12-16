// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Opening the database: connection settings, the file lock, schema creation,
//! migration, and reading the stored torrents.
//!
//! `PRAGMA user_version` holds the schema version. The store initializes an
//! empty database or migrates schema 20 or 21 in one transaction.
//! Names follow ADR 8's schema conventions.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior};
use url::Url;

use torrplay_core::id::{InfoHashV1, TorrentId};
use torrplay_core::library::{self, Kind, Library};
use torrplay_core::lifecycle::{Configuration, DesiredState, StorageMode};
use torrplay_core::settings::{self, Explicit, Stored};

use crate::images::{self, Images};
use crate::{StoreError, StoredTorrent};

/// The schema version this build creates and opens.
pub(crate) const VERSION: i32 = 22;
const TRACKER_VERSION: i32 = 21;
const GRACE_VERSION: i32 = 20;

const SCHEMA: &str = include_str!("schema.sql");
const MIGRATE_FROM_20: &str =
    "ALTER TABLE settings ADD COLUMN additional_trackers TEXT NOT NULL DEFAULT '[]';";
const MIGRATE_FROM_21: &str = "
    CREATE TABLE progress_revision_epoch (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        epoch BLOB NOT NULL CHECK (length(epoch) = 16)
    ) STRICT;
    INSERT INTO progress_revision_epoch (id, epoch) VALUES (1, randomblob(16));
    CREATE TABLE torrent_progress_epochs (
        info_hash BLOB PRIMARY KEY CHECK (length(info_hash) = 20),
        epoch BLOB NOT NULL CHECK (length(epoch) = 16),
        torrent_id TEXT REFERENCES torrents (id) ON DELETE CASCADE,
        absent_since_ns INTEGER CHECK (absent_since_ns >= 0)
    ) STRICT;
    CREATE INDEX torrent_progress_epochs_torrent_id_absent_since_ns_idx
        ON torrent_progress_epochs (torrent_id, ifnull(absent_since_ns, -1));
    CREATE TABLE progress_revisions (
        profile_id TEXT NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
        info_hash BLOB NOT NULL CHECK (length(info_hash) = 20),
        file_id TEXT NOT NULL,
        revision TEXT NOT NULL,
        touched_at_ns INTEGER NOT NULL CHECK (touched_at_ns >= 0),
        temporary INTEGER NOT NULL DEFAULT 0 CHECK (temporary IN (0, 1)),
        PRIMARY KEY (profile_id, info_hash, file_id)
    ) STRICT;
    INSERT INTO progress_revisions
        SELECT profile_id, info_hash, file_id, revision, touched_at_ns,
            NOT EXISTS (SELECT 1 FROM torrents WHERE torrents.info_hash = pending.info_hash)
        FROM progress_write_permits AS pending;
    DROP TABLE progress_write_permits;
    CREATE INDEX progress_revisions_info_hash_idx ON progress_revisions (info_hash);
    CREATE INDEX progress_revisions_touched_at_ns_idx
        ON progress_revisions (touched_at_ns) WHERE temporary = 1;
";

/// Opens, initializes, or migrates the database at `path` and takes its lock.
pub(crate) fn open(path: &Path) -> Result<Connection, StoreError> {
    let resolved_path = path.canonicalize();
    let sidecar_base = resolved_path.as_deref().unwrap_or(path);
    // SQLite may roll back a hot journal before executing its first query.
    // Reject such a file without permitting that write. TorrPlay uses WAL.
    if !absent(&sidecar(sidecar_base, "-journal")) {
        let probe = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        probe.busy_timeout(Duration::ZERO)?;
        check_version(&probe, path, true)?;
    }
    let wal = sidecar(sidecar_base, "-wal");
    let wal_was_absent = absent(&wal);
    let mut connection = Connection::open(path)?;
    // Nothing else may hold the file, so waiting for it would only delay the
    // failure; rusqlite's default is to wait five seconds.
    connection.busy_timeout(Duration::ZERO)?;
    // One connection holds the file for the store's whole life, so a second
    // process fails at once instead of waiting. WAL's shared memory then lives
    // in the process, which nothing else needs.
    connection.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
    // The committed version may be in the WAL. Reading it must not let
    // SQLite checkpoint or remove that WAL when a rejected connection closes.
    connection.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    if let Err(error) = check_version(&connection, path, true) {
        if rejected_schema(&error)
            && wal_was_absent
            && std::fs::metadata(&wal).is_ok_and(|metadata| metadata.len() == 0)
        {
            // SQLite can open a new empty WAL while reading a checkpointed
            // database. There are no frames to checkpoint in that case.
            let _ = connection.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false);
        }
        return Err(error);
    }
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .map_err(|error| open_failed(error, path))?;
    // Durable once a commit returns, as ADR 8 decides.
    connection.pragma_update(None, "synchronous", "FULL")?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Exclusive)
        .map_err(|error| open_failed(error, path))?;
    let found = check_version(&transaction, path, true)?;
    if found == 0 {
        transaction.execute_batch(SCHEMA)?;
        transaction.pragma_update(None, "user_version", VERSION)?;
    }
    transaction.commit()?;
    if matches!(found, GRACE_VERSION | TRACKER_VERSION) {
        // The connection retains the exclusive lock across transactions.
        // VACUUM INTO includes committed WAL data and needs its own transaction.
        backup_before_migration(&connection, path, found, sync_backup_directory)?;
        let migration = connection.transaction_with_behavior(TransactionBehavior::Exclusive)?;
        if found == GRACE_VERSION {
            migration.execute_batch(MIGRATE_FROM_20)?;
        }
        migration.execute_batch(MIGRATE_FROM_21)?;
        commit_migration(migration)?;
    }
    connection.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
    Ok(connection)
}

fn commit_migration(migration: rusqlite::Transaction<'_>) -> Result<(), StoreError> {
    validate_layout(&migration, VERSION)?;
    migration.pragma_update(None, "user_version", VERSION)?;
    migration.commit()?;
    Ok(())
}

fn sync_backup_directory(directory: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(directory)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

fn backup_before_migration(
    connection: &Connection,
    path: &Path,
    version: i32,
    sync_directory: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), StoreError> {
    let backup = sidecar(path, &format!(".v{version}.bak"));
    let fail = |source| StoreError::MigrationBackup {
        path: backup.clone(),
        source,
    };
    let directory = backup
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let staging = tempfile::Builder::new()
        .prefix("backup-migration-")
        .suffix(".tmp")
        .tempfile_in(directory)
        .map_err(fail)?;
    // Unix paths are byte strings. Bind the exact filename bytes and let
    // SQLite interpret them as a filename without a lossy Rust conversion.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        connection.execute(
            "VACUUM INTO CAST(?1 AS TEXT)",
            [staging.path().as_os_str().as_bytes()],
        )?;
    }
    #[cfg(not(unix))]
    {
        let target = staging.path().to_str().ok_or_else(|| {
            fail(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "the backup path is not UTF-8",
            ))
        })?;
        connection.execute("VACUUM INTO ?1", [target])?;
    }
    if backup.try_exists().map_err(fail)? {
        if !backup.is_file() {
            return Err(fail(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the rollback copy must be a regular file",
            )));
        }
        // Compare with a fresh snapshot, including the committed WAL. A
        // structurally sound SQLite file can belong to another database.
        fn digest(path: &Path) -> std::io::Result<[u8; 32]> {
            use sha2::{Digest, Sha256};
            use std::io::Read;

            let mut hash = Sha256::new();
            let mut file = std::fs::File::open(path)?;
            let mut buffer = [0; 8192];
            loop {
                let n = file.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                hash.update(&buffer[..n]);
            }
            Ok(hash.finalize().into())
        }
        if digest(&backup).map_err(fail)? != digest(staging.path()).map_err(fail)? {
            return Err(fail(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the existing rollback copy differs from the current database",
            )));
        }
    } else {
        staging.as_file().sync_all().map_err(fail)?;
        staging
            .persist_noclobber(&backup)
            .map_err(|error| fail(error.error))?;
    }
    // A previous attempt may have published the name but failed to sync it.
    sync_directory(directory).map_err(fail)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut sidecar = path.as_os_str().to_owned();
    sidecar.push(suffix);
    PathBuf::from(sidecar)
}

fn absent(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}

fn open_failed(error: rusqlite::Error, path: &Path) -> StoreError {
    if matches!(&error, rusqlite::Error::SqliteFailure(error, _)
        if error.extended_code == rusqlite::ffi::SQLITE_READONLY_ROLLBACK)
    {
        return StoreError::RollbackRecoveryRequired {
            path: path.to_owned(),
        };
    }
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => StoreError::InUse {
            path: path.to_owned(),
        },
        _ => error.into(),
    }
}

fn rejected_schema(error: &StoreError) -> bool {
    matches!(
        error,
        StoreError::UnsupportedSchema { .. } | StoreError::IncompatibleSchema { .. }
    )
}

// Compare SQLite's stored DDL so keys, constraints, defaults, index
// expressions and STRICT flags are checked along with column names.
// ALTER TABLE quotes renamed tables and inserts commas before added columns.
// Preserve whitespace inside SQL literals, including escaped quotes.
fn canonical_ddl(sql: &str) -> String {
    let mut result = String::new();
    for (i, part) in sql.split('\'').enumerate() {
        if i != 0 {
            result.push('\'');
        }
        if i % 2 == 1 {
            result.push_str(part);
        } else {
            let words = part.split_ascii_whitespace().collect::<Vec<_>>().join(" ");
            result.push_str(&words.replace(" ,", ",").replace(" )", ")").replace(
                "CREATE TABLE \"torrent_metainfo\"",
                "CREATE TABLE torrent_metainfo",
            ));
        }
    }
    result
}

fn validate_layout(connection: &Connection, version: i32) -> Result<(), StoreError> {
    let reference = Connection::open_in_memory()?;
    if version == VERSION {
        reference.execute_batch(SCHEMA)?;
    } else {
        reference.execute_batch(include_str!("schema20.sql"))?;
        if version == TRACKER_VERSION {
            reference.execute_batch(MIGRATE_FROM_20)?;
        }
    }
    // SQLite owns autoindexes and ANALYZE statistics. The table DDL
    // already describes the constraints that create autoindexes.
    const OBJECTS: &str = "SELECT type, name, tbl_name, sql FROM sqlite_schema
                          WHERE name NOT GLOB 'sqlite_*' ORDER BY type, name";
    let mut expected = reference.prepare(OBJECTS)?;
    let mut actual = connection.prepare(OBJECTS)?;
    let mut rows = actual.query([])?;
    let mut definitions = expected.query([])?;
    let mismatch = || StoreError::IncompatibleSchema { version };
    while let Some(definition) = definitions.next()? {
        let row = rows.next()?.ok_or_else(mismatch)?;
        for i in 0..3 {
            if row.get_ref(i)? != definition.get_ref(i)? {
                return Err(mismatch());
            }
        }
        if canonical_ddl(&row.get::<_, String>(3)?)
            != canonical_ddl(&definition.get::<_, String>(3)?)
        {
            return Err(mismatch());
        }
    }
    if rows.next()?.is_some() {
        return Err(mismatch());
    }
    if version == VERSION
        && !connection.query_row(
            "SELECT count(*) = 1 AND id = 1 AND typeof(epoch) = 'blob' AND length(epoch) = 16
         FROM progress_revision_epoch",
            [],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Err(mismatch());
    }
    Ok(())
}

fn check_version(
    connection: &Connection,
    path: &Path,
    allow_empty: bool,
) -> Result<i32, StoreError> {
    let found = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| open_failed(error, path))?;
    if matches!(found, GRACE_VERSION | TRACKER_VERSION | VERSION) {
        validate_layout(connection, found)?;
        return Ok(found);
    }
    if found == 0 && allow_empty {
        let empty: bool = connection
            .query_row(
                "SELECT NOT EXISTS (SELECT 1 FROM sqlite_schema)",
                [],
                |row| row.get(0),
            )
            .map_err(|error| open_failed(error, path))?;
        if empty {
            return Ok(found);
        }
    }
    Err(StoreError::UnsupportedSchema {
        found,
        supported: VERSION,
    })
}

/// Reads the IDs of torrents that use disk storage or are switching to or from it.
pub(crate) fn existing_disk_torrent_ids(path: &Path) -> Result<HashSet<TorrentId>, StoreError> {
    // Even a read-only SQLite connection can create WAL sidecars. When the
    // version is already known to be unsupported, reject without opening one.
    if let Some(error) = checkpointed_schema_rejection(path) {
        return Err(error);
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::ZERO)?;
    check_version(&connection, path, false)?;
    let mut statement = connection.prepare(
        "SELECT id FROM torrents WHERE storage_mode = 'disk' OR desired_storage_mode = 'disk'",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut ids = HashSet::new();
    for row in rows {
        if let Some(id) = TorrentId::from_stored(&row?) {
            ids.insert(id);
        }
    }
    Ok(ids)
}

/// Reads a checkpointed SQLite header for rejection only. SQLite still locks
/// and validates any database we accept or whose committed version may differ.
fn checkpointed_schema_rejection(path: &Path) -> Option<StoreError> {
    let path = path.canonicalize().ok()?;
    let wal = sidecar(&path, "-wal");
    let journal = sidecar(&path, "-journal");
    let no_sidecars = || absent(&wal) && absent(&journal);
    if !no_sidecars() {
        return None;
    }
    // An immutable probe reads the main file without making sidecars. Keep
    // the open inside SQLite so it coordinates with existing VFS handles.
    let mut uri = Url::from_file_path(&path).ok()?;
    uri.set_query(Some("immutable=1"));
    let probe = Connection::open_with_flags(
        uri.as_str(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .ok()?;
    probe.busy_timeout(Duration::ZERO).ok()?;
    let error = check_version(&probe, &path, false).err()?;
    (rejected_schema(&error) && no_sidecars()).then_some(error)
}

/// Reads every stored torrent in creation order, in one transaction.
pub(crate) fn torrents(connection: &mut Connection) -> Result<Vec<StoredTorrent>, StoreError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let mut categories = labels(&transaction, "torrent_categories")?;
    let mut genres = labels(&transaction, "torrent_genres")?;
    let mut posters = images::all(&transaction, Images::Posters)?;
    let mut statement = transaction.prepare(
        "SELECT t.id, t.info_hash, t.created_at_ns, t.desired_state, t.configuration_version,
                t.magnet_uri, f.bytes, t.desired_storage_mode, t.storage_mode,
                t.title, t.kind, t.year, t.description, t.imdb_id
         FROM torrents t LEFT JOIN torrent_metainfo f ON f.torrent_id = t.id
         ORDER BY t.created_at_ns, t.id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Vec<u8>>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<Vec<u8>>>(6)?,
            row.get::<_, String>(7)?,
            row.get::<_, String>(8)?,
            (
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<String>>(10)?,
                row.get::<_, Option<i64>>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, Option<String>>(13)?,
            ),
        ))
    })?;
    let mut torrents = Vec::new();
    for row in rows {
        let (
            id,
            info_hash,
            created_at_ns,
            desired_state,
            version,
            magnet_uri,
            metainfo,
            desired_storage_mode,
            storage_mode,
            (title, kind, year, description, imdb_id),
        ) = row?;
        let corrupt = |what: &str| StoreError::Corrupt(format!("torrent {id}: {what}"));
        let info_hash: [u8; 20] = info_hash
            .try_into()
            .map_err(|_| corrupt("the info hash is not 20 bytes"))?;
        let created_at =
            from_ns(created_at_ns).ok_or_else(|| corrupt("the creation time is out of range"))?;
        let desired_state =
            DesiredState::parse(&desired_state).ok_or_else(|| corrupt("unknown desired state"))?;
        let parse_mode =
            |mode: &str| StorageMode::parse(mode).ok_or_else(|| corrupt("unknown storage mode"));
        let desired_storage_mode = parse_mode(&desired_storage_mode)?;
        let storage_mode = parse_mode(&storage_mode)?;
        let library = Library {
            title,
            kind: kind
                .map(|kind| Kind::parse(&kind).ok_or_else(|| corrupt("unknown kind")))
                .transpose()?,
            year: year
                .map(|year| u16::try_from(year).map_err(|_| corrupt("the year is out of range")))
                .transpose()?,
            imdb_id: imdb_id
                .map(|imdb_id| {
                    library::is_imdb_id(&imdb_id)
                        .then_some(imdb_id)
                        .ok_or_else(|| corrupt("the IMDb ID is malformed"))
                })
                .transpose()?,
            description,
            categories: categories.remove(&id).unwrap_or_default(),
            genres: genres.remove(&id).unwrap_or_default(),
        };
        let configuration = u64::try_from(version)
            .ok()
            .and_then(|version| {
                Configuration::from_stored(desired_state, desired_storage_mode, library, version)
            })
            .ok_or_else(|| corrupt("the configuration version is out of range"))?;
        if magnet_uri.is_none() && metainfo.is_none() {
            return Err(corrupt("neither a magnet URI nor a torrent file"));
        }
        torrents.push(StoredTorrent {
            id: TorrentId::from_stored(&id).ok_or_else(|| corrupt("malformed ID"))?,
            info_hash: InfoHashV1::from_bytes(info_hash),
            created_at,
            configuration,
            storage_mode,
            poster: posters.remove(&id),
            magnet_uri,
            metainfo,
        });
    }
    drop(statement);
    transaction.commit()?;
    Ok(torrents)
}

/// Reads every torrent's categories or genres from `table`, in order.
fn labels(
    connection: &Connection,
    table: &str,
) -> Result<HashMap<String, Vec<String>>, StoreError> {
    let mut statement = connection.prepare(&format!(
        "SELECT torrent_id, name FROM {table} ORDER BY torrent_id, position"
    ))?;
    let mut labels: HashMap<String, Vec<String>> = HashMap::new();
    for row in statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))? {
        let (id, name): (String, String) = row?;
        labels.entry(id).or_default().push(name);
    }
    Ok(labels)
}

/// A time from SQLite's signed integer of nanoseconds since the Unix epoch.
pub(crate) fn from_ns(nanos: i64) -> Option<SystemTime> {
    u64::try_from(nanos)
        .ok()
        .and_then(|nanos| SystemTime::UNIX_EPOCH.checked_add(Duration::from_nanos(nanos)))
}

/// A time as SQLite's signed integer of nanoseconds since the Unix epoch,
/// which reaches the year 2262.
pub(crate) fn to_ns(time: SystemTime) -> Result<i64, StoreError> {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_nanos()).ok())
        .ok_or_else(|| StoreError::Corrupt("a time is out of range".into()))
}

/// A configuration version as SQLite's signed integer.
pub(crate) fn version(configuration: &Configuration) -> Result<i64, StoreError> {
    i64::try_from(configuration.version())
        .map_err(|_| StoreError::Corrupt("the configuration version is out of range".into()))
}

/// Returns the media server's device UUID, drawing and storing one the first
/// time.
pub(crate) fn media_server_udn(connection: &mut Connection) -> Result<String, StoreError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let stored = transaction
        .query_row("SELECT udn FROM media_server WHERE id = 1", [], |row| {
            row.get::<_, String>(0)
        })
        .optional()?;
    let udn = match stored {
        Some(udn) => udn,
        None => {
            let udn = torrplay_core::id::random_uuid()
                .map_err(|error| StoreError::Corrupt(error.to_string()))?;
            transaction.execute("INSERT INTO media_server (id, udn) VALUES (1, ?1)", [&udn])?;
            udn
        }
    };
    transaction.commit()?;
    Ok(udn)
}

/// Returns whether the last run shut down cleanly, and records this run as
/// not yet shut down. A database no run recorded counts as clean.
pub(crate) fn begin_run(connection: &mut Connection) -> Result<bool, StoreError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let clean = transaction
        .query_row("SELECT clean_shutdown FROM runs WHERE id = 1", [], |row| {
            row.get::<_, bool>(0)
        })
        .optional()?
        .unwrap_or(true);
    transaction.execute(
        "INSERT INTO runs (id, clean_shutdown) VALUES (1, 0)
         ON CONFLICT (id) DO UPDATE SET clean_shutdown = 0",
        [],
    )?;
    transaction.commit()?;
    Ok(clean)
}

/// Reads the stored settings, or the defaults if none were stored.
pub(crate) fn settings(connection: &Connection) -> Result<Stored, StoreError> {
    let row = connection
        .query_row(
            "SELECT version, piece_wait_seconds, idle_reader_timeout_seconds, idle_reader_limit_per_torrent,
                    idle_reader_limit, drain_period_seconds, peer_limit, cache_capacity_bytes,
                    temporary_idle_seconds, temporary_grace_seconds, temporary_torrent_limit, temporary_progress_seconds,
                    background_downloads_enabled, dlna_enabled, dlna_name, dht_enabled, log_level, additional_trackers
             FROM settings WHERE id = 1",
            [],
            |row| {
                let mut values = [None; settings::ALL.len()];
                for (index, value) in values.iter_mut().enumerate() {
                    *value = row.get::<_, Option<i64>>(index + 1)?;
                }
                let others = settings::ALL.len() + 1;
                let switches = (
                    row.get::<_, Option<bool>>(others)?,
                    row.get::<_, Option<bool>>(others + 1)?,
                    row.get::<_, Option<String>>(others + 2)?,
                    row.get::<_, Option<bool>>(others + 3)?,
                    row.get::<_, Option<String>>(others + 4)?,
                    row.get::<_, String>(others + 5)?,
                );
                Ok((row.get::<_, i64>(0)?, values, switches))
            },
        )
        .optional()?;
    let Some((
        version,
        values,
        (
            background_downloads_enabled,
            dlna_enabled,
            dlna_name,
            dht_enabled,
            log_level,
            additional_trackers,
        ),
    )) = row
    else {
        return Ok(Stored::default());
    };
    let corrupt = |what: &str| StoreError::Corrupt(format!("settings: {what}"));
    let version = u64::try_from(version)
        .ok()
        .filter(|&version| version >= 1)
        .ok_or_else(|| corrupt("the version is out of range"))?;
    let log_level = log_level
        .map(|name| settings::LogLevel::parse(&name).ok_or_else(|| corrupt("the log level")))
        .transpose()?;
    let mut explicit = Explicit {
        background_downloads_enabled,
        dlna_enabled,
        dlna_name,
        dht_enabled,
        log_level,
        additional_trackers: serde_json::from_str(&additional_trackers)
            .map_err(|_| corrupt("the additional tracker list"))?,
        ..Explicit::default()
    };
    for (bounds, value) in settings::ALL.iter().zip(values) {
        let value = value
            .map(|value| u64::try_from(value).map_err(|_| corrupt(bounds.name)))
            .transpose()?;
        if let Some(slot) = explicit.slot(bounds.name) {
            *slot = value;
        }
    }
    Ok(Stored { explicit, version })
}

/// Replaces the stored settings.
pub(crate) fn set_settings(connection: &Connection, stored: &Stored) -> Result<(), StoreError> {
    let version = i64::try_from(stored.version)
        .map_err(|_| StoreError::Corrupt("the settings version is out of range".into()))?;
    let explicit = &stored.explicit;
    let mut values = [None; settings::ALL.len()];
    for (value, explicit) in values.iter_mut().zip([
        explicit.piece_wait_seconds,
        explicit.idle_reader_timeout_seconds,
        explicit.idle_reader_limit_per_torrent,
        explicit.idle_reader_limit,
        explicit.drain_period_seconds,
        explicit.peer_limit,
        explicit.cache_capacity_bytes,
        explicit.temporary_idle_seconds,
        explicit.temporary_grace_seconds,
        explicit.temporary_torrent_limit,
        explicit.temporary_progress_seconds,
    ]) {
        *value = explicit
            .map(i64::try_from)
            .transpose()
            .map_err(|_| StoreError::Corrupt("a setting is out of range".into()))?;
    }
    let [
        piece_wait,
        idle_reader_timeout,
        per_torrent,
        total,
        drain,
        peers,
        capacity,
        temporary_idle,
        temporary_grace,
        temporary_limit,
        temporary_progress,
    ] = values;
    connection.execute(
        "INSERT INTO settings (id, version, piece_wait_seconds, idle_reader_timeout_seconds,
                               idle_reader_limit_per_torrent, idle_reader_limit,
                               drain_period_seconds, peer_limit, cache_capacity_bytes,
                               temporary_idle_seconds, temporary_grace_seconds, temporary_torrent_limit,
                               temporary_progress_seconds,
                               background_downloads_enabled, dlna_enabled, dlna_name,
                               dht_enabled, log_level, additional_trackers)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
         ON CONFLICT (id) DO UPDATE SET
             version = excluded.version,
             piece_wait_seconds = excluded.piece_wait_seconds,
             idle_reader_timeout_seconds = excluded.idle_reader_timeout_seconds,
             idle_reader_limit_per_torrent = excluded.idle_reader_limit_per_torrent,
             idle_reader_limit = excluded.idle_reader_limit,
             drain_period_seconds = excluded.drain_period_seconds,
             peer_limit = excluded.peer_limit,
             cache_capacity_bytes = excluded.cache_capacity_bytes,
             temporary_idle_seconds = excluded.temporary_idle_seconds,
             temporary_grace_seconds = excluded.temporary_grace_seconds,
             temporary_torrent_limit = excluded.temporary_torrent_limit,
             temporary_progress_seconds = excluded.temporary_progress_seconds,
             background_downloads_enabled = excluded.background_downloads_enabled,
             dlna_enabled = excluded.dlna_enabled,
             dlna_name = excluded.dlna_name,
             dht_enabled = excluded.dht_enabled,
             log_level = excluded.log_level,
             additional_trackers = excluded.additional_trackers",
        rusqlite::params![
            version,
            piece_wait,
            idle_reader_timeout,
            per_torrent,
            total,
            drain,
            peers,
            capacity,
            temporary_idle,
            temporary_grace,
            temporary_limit,
            temporary_progress,
            explicit.background_downloads_enabled,
            explicit.dlna_enabled,
            explicit.dlna_name,
            explicit.dht_enabled,
            explicit.log_level.map(settings::LogLevel::as_str),
            serde_json::to_string(&explicit.additional_trackers)
                .map_err(|_| StoreError::Corrupt("the additional tracker list".into()))?
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_incomplete_migration_rolls_back_before_the_version_changes() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(include_str!("schema20.sql"))
            .unwrap();
        let migration = connection.transaction().unwrap();
        migration.execute_batch(MIGRATE_FROM_20).unwrap();
        migration.execute_batch(MIGRATE_FROM_21).unwrap();
        migration
            .execute_batch("DROP INDEX progress_revisions_touched_at_ns_idx")
            .unwrap();
        assert!(matches!(
            commit_migration(migration),
            Err(StoreError::IncompatibleSchema { version: VERSION })
        ));
        assert_eq!(
            connection
                .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
                .unwrap(),
            GRACE_VERSION
        );
        validate_layout(&connection, GRACE_VERSION).unwrap();
    }

    #[test]
    fn migration_requires_a_durable_backup_name_even_on_retry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("torrplay.db");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(include_str!("schema20.sql"))
            .unwrap();
        for _ in 0..2 {
            let result = backup_before_migration(&connection, &path, GRACE_VERSION, |parent| {
                assert_eq!(parent, directory.path());
                assert!(parent.join("torrplay.db.v20.bak").is_file());
                Err(std::io::Error::other("directory sync failed"))
            });
            assert!(
                matches!(result, Err(StoreError::MigrationBackup { source, .. }) if source.kind() == std::io::ErrorKind::Other)
            );
        }
        drop(connection);
        let migrated = open(&path).unwrap();
        assert_eq!(
            migrated
                .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
                .unwrap(),
            VERSION
        );
    }
}
