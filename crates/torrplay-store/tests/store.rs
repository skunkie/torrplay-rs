// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The store against real database files.

// Cases and their helpers assert as tests do; clippy's test exemption
// covers only test functions.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime};

use tempfile::TempDir;
use torrplay_core::credentials::{AccessToken, PasswordHash, Scope, SigningKey, new_secret};
use torrplay_core::id::{
    AccessTokenId, FileId, InfoHashV1, ProfileId, TORRENT_ID_RANDOM_BYTES, TorrentId, UpNextEntryId,
};
use torrplay_core::image::{ImageInfo, ImageType};
use torrplay_core::library::{Kind, Library};
use torrplay_core::lifecycle::{Configuration, DesiredState, StorageMode};
use torrplay_core::profiles::{Profile, ProfileKind, Progress, TitleKey, TitleProgress};
use torrplay_core::settings::{Explicit, LogLevel};
use torrplay_store::{
    FILE_NAME, ProgressRevisionKey, Replacement, Snapshot, Store, StoreError, StoredDismissal,
    StoredProgress, StoredSettings, StoredTemporaryProgress, StoredTitleProgress, StoredTorrent,
};

const UNDO_VERSION_23: &str =
    "ALTER TABLE settings DROP COLUMN memory_torrent_idle_timeout_seconds;";
const UNDO_VERSION_21: &str = "ALTER TABLE settings DROP COLUMN additional_trackers;";
const UNDO_VERSION_20: &str = "ALTER TABLE settings DROP COLUMN temporary_torrent_grace_seconds;";
const UNDO_PROGRESS_TABLES: &str = "DROP TABLE progress_revisions;
    DROP TABLE torrent_progress_epochs;
    DROP TABLE progress_revision_epoch;";

/// Turns a database back into version 17, before names were aligned with the
/// contract: info hashes of temporary progress as hexadecimal text, and the
/// access tokens' constraint named as version 16 named it.
const UNDO_VERSION_18: &str = "ALTER TABLE settings
        RENAME COLUMN background_downloads_enabled TO background_downloads;
    ALTER TABLE settings RENAME COLUMN temporary_torrent_limit TO temporary_torrents_max;
    ALTER TABLE settings RENAME COLUMN idle_reader_limit TO idle_readers_total;
    ALTER TABLE settings
        RENAME COLUMN torrent_idle_reader_limit TO idle_readers_per_torrent;
    ALTER TABLE settings RENAME COLUMN idle_reader_timeout_seconds TO idle_timeout_seconds;
    ALTER TABLE torrent_metainfo RENAME TO torrent_files;
    ALTER TABLE up_next_dismissals RENAME COLUMN up_next_entry_id TO entry_id;
    CREATE TABLE temporary_progress_v17 (
        profile_id TEXT NOT NULL REFERENCES profiles (id) ON DELETE CASCADE,
        info_hash TEXT NOT NULL,
        file_id TEXT NOT NULL,
        position_ms INTEGER NOT NULL CHECK (position_ms >= 0),
        duration_ms INTEGER NOT NULL CHECK (duration_ms > 0 AND position_ms <= duration_ms),
        viewed_at_ns INTEGER CHECK (viewed_at_ns >= 0),
        updated_at_ns INTEGER NOT NULL CHECK (updated_at_ns >= 0),
        PRIMARY KEY (profile_id, info_hash, file_id)
    ) STRICT;
    INSERT INTO temporary_progress_v17 SELECT profile_id, lower(hex(info_hash)), file_id,
        position_ms, duration_ms, viewed_at_ns, updated_at_ns FROM temporary_progress;
    DROP TABLE temporary_progress;
    ALTER TABLE temporary_progress_v17 RENAME TO temporary_progress;
    CREATE TABLE access_tokens_v16 (
        id TEXT PRIMARY KEY,
        secret_digest BLOB NOT NULL CHECK (length(secret_digest) = 32),
        name TEXT NOT NULL,
        scope TEXT NOT NULL CHECK (scope IN ('api', 'playback', 'metrics')),
        created_at_ns INTEGER NOT NULL CHECK (created_at_ns >= 0),
        expires_at_ns INTEGER CHECK (expires_at_ns >= 0),
        last_used_at_ns INTEGER CHECK (last_used_at_ns >= 0),
        CONSTRAINT access_tokens_v16_secret_digest_key UNIQUE (secret_digest)
    ) STRICT;
    INSERT INTO access_tokens_v16 SELECT * FROM access_tokens;
    DROP TABLE access_tokens;
    ALTER TABLE access_tokens_v16 RENAME TO access_tokens;";

/// Turns a database back into version 16, before IMDb IDs.
const UNDO_VERSION_17: &str = "ALTER TABLE torrents DROP COLUMN imdb_id;";
/// Turns a database back into version 15, before the metrics scope, keeping
/// the access tokens.
const UNDO_VERSION_16: &str = "CREATE TABLE access_tokens_v15 (
        id TEXT PRIMARY KEY,
        secret_digest BLOB NOT NULL CHECK (length(secret_digest) = 32),
        name TEXT NOT NULL,
        scope TEXT NOT NULL CHECK (scope IN ('api', 'playback')),
        created_at_ns INTEGER NOT NULL CHECK (created_at_ns >= 0),
        expires_at_ns INTEGER CHECK (expires_at_ns >= 0),
        last_used_at_ns INTEGER CHECK (last_used_at_ns >= 0),
        CONSTRAINT access_tokens_secret_digest_key UNIQUE (secret_digest)
    ) STRICT;
    INSERT INTO access_tokens_v15 SELECT * FROM access_tokens;
    DROP TABLE access_tokens;
    ALTER TABLE access_tokens_v15 RENAME TO access_tokens;";

/// Turns a database back into version 14, before temporary torrents'
/// progress.
const UNDO_VERSION_15: &str = "DROP TABLE temporary_progress;
    ALTER TABLE settings DROP COLUMN temporary_torrent_progress_retention_seconds;";

/// Turns a database back into version 13, before title progress.
const UNDO_VERSION_14: &str = "DROP TABLE title_progress;";

/// Turns a database back into version 12, before profile kinds.
const UNDO_VERSION_13: &str = "DROP INDEX profiles_kind_device_key;
    ALTER TABLE profiles DROP COLUMN kind;";

/// Turns a database back into version 11, before the temporary torrents'
/// settings.
const UNDO_VERSION_12: &str = "ALTER TABLE settings DROP COLUMN temporary_torrents_max;
    ALTER TABLE settings DROP COLUMN temporary_torrent_idle_timeout_seconds;";

/// Turns a database back into version 10, before the name, DHT, and log
/// level settings.
const UNDO_VERSION_11: &str = "ALTER TABLE settings DROP COLUMN log_level;
    ALTER TABLE settings DROP COLUMN dht_enabled;
    ALTER TABLE settings DROP COLUMN dlna_name;";

/// Turns a database back into version 9, before the media server.
const UNDO_VERSION_10: &str = "DROP TABLE media_server;
    ALTER TABLE settings DROP COLUMN dlna_enabled;";

/// Turns a database back into version 8, before credentials.
const UNDO_VERSION_9: &str = "DROP TABLE access_tokens;
    DROP TABLE credentials;";

/// Turns a database back into version 7, before profiles.
const UNDO_VERSION_8: &str = "DROP TABLE up_next_dismissals;
    DROP TABLE progress;
    DROP TABLE profile_avatars;
    DROP TABLE profiles;";

/// Turns a database back into version 6, before the library.
const UNDO_VERSION_7: &str = "DROP TABLE torrent_posters;
    DROP TABLE torrent_genres;
    DROP TABLE torrent_categories;
    ALTER TABLE torrents DROP COLUMN description;
    ALTER TABLE torrents DROP COLUMN year;
    ALTER TABLE torrents DROP COLUMN kind;
    ALTER TABLE torrents DROP COLUMN title;";

fn id(n: u32) -> TorrentId {
    let mut bytes = [0; TORRENT_ID_RANDOM_BYTES];
    bytes[..4].copy_from_slice(&n.to_be_bytes());
    TorrentId::from_random_bytes(bytes)
}

fn info_hash(n: u32) -> InfoHashV1 {
    let mut bytes = [0; 20];
    bytes[..4].copy_from_slice(&n.to_be_bytes());
    InfoHashV1::from_bytes(bytes)
}

/// A torrent created `nanos` after the epoch: from a torrent file if `n` is
/// even, from a magnet URI otherwise.
fn torrent(n: u32, nanos: u64) -> StoredTorrent {
    let file = n.is_multiple_of(2);
    StoredTorrent {
        id: id(n),
        info_hash: info_hash(n),
        created_at: SystemTime::UNIX_EPOCH + Duration::from_nanos(nanos),
        // Every third asks for disk storage that is not in effect yet, as
        // after an interrupted transition, so both modes must round-trip.
        configuration: Configuration::new(DesiredState::Started).with_storage_mode(
            if n.is_multiple_of(3) {
                StorageMode::Disk
            } else {
                StorageMode::Memory
            },
        ),
        storage_mode: StorageMode::Memory,
        magnet_uri: (!file).then(|| format!("magnet:?xt=urn:btih:{}", info_hash(n))),
        metainfo: file.then(|| vec![(n % 251) as u8; 1000 + n as usize]),
        poster: None,
    }
}

/// Opens the store in `dir` and returns it with its torrents.
fn open(dir: &TempDir) -> (Store, Vec<StoredTorrent>) {
    let (store, contents) = Store::open(dir.path()).expect("the store opens");
    (store, contents.torrents)
}

#[tokio::test]
async fn torrents_survive_a_reopen_in_creation_order() {
    let dir = TempDir::new().unwrap();
    // Out of insertion order, two sharing a creation time to the nanosecond,
    // and one with sub-millisecond precision.
    let torrents = [
        torrent(1, 3_000_000_123),
        torrent(2, 1_000_000_000),
        torrent(3, 2_000_000_000),
        torrent(4, 2_000_000_000),
        torrent(5, 1_700_000_000_000_000_001),
    ];
    {
        let (store, stored) = open(&dir);
        assert!(stored.is_empty(), "a new database is empty");
        for torrent in &torrents {
            store.insert(torrent.clone()).await.unwrap();
        }
        store.close().await.unwrap();
    }
    let (_store, stored) = open(&dir);
    let mut expected = torrents.to_vec();
    expected.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    assert_eq!(stored, expected);
}

#[tokio::test]
async fn configurations_and_retrieved_metainfo_are_stored() {
    let dir = TempDir::new().unwrap();
    let magnet = torrent(1, 10);
    let upload = torrent(2, 20);
    let mut paused = magnet.configuration.clone();
    paused.set_desired_state(DesiredState::Paused);
    {
        let (store, _) = open(&dir);
        store.insert(magnet.clone()).await.unwrap();
        store.insert(upload.clone()).await.unwrap();
        store.set_configuration(&magnet.id, &paused).await.unwrap();
        assert_eq!(
            store.metainfo(&magnet.id).await.unwrap(),
            None,
            "no torrent file before metadata is retrieved"
        );
        store
            .set_metainfo(&magnet.id, b"retrieved".to_vec())
            .await
            .unwrap();
        store
            .set_metainfo(&magnet.id, b"retrieved again".to_vec())
            .await
            .unwrap();
        store
            .set_metainfo(&upload.id, b"another".to_vec())
            .await
            .unwrap();
        assert!(matches!(
            store.set_configuration(&id(9), &paused).await,
            Err(StoreError::UnknownTorrent)
        ));
        assert!(matches!(
            store.set_metainfo(&id(9), b"x".to_vec()).await,
            Err(StoreError::UnknownTorrent)
        ));
        assert_eq!(
            store.metainfo(&magnet.id).await.unwrap().as_deref(),
            Some(&b"retrieved"[..])
        );
        assert_eq!(
            store.metainfo(&upload.id).await.unwrap(),
            upload.metainfo,
            "an upload's original bytes, not the later file"
        );
        assert!(matches!(
            store.metainfo(&id(9)).await,
            Err(StoreError::UnknownTorrent)
        ));
    }
    let (_store, stored) = open(&dir);
    assert_eq!(stored[0].configuration, paused);
    assert_eq!(
        stored[0].configuration.etag(),
        paused.etag(),
        "the entity tag survives"
    );
    assert_eq!(
        stored[0].metainfo.as_deref(),
        Some(&b"retrieved"[..]),
        "the first torrent file is kept"
    );
    assert_eq!(
        stored[0].magnet_uri, magnet.magnet_uri,
        "and the magnet URI"
    );
    assert_eq!(stored[1], upload, "an upload keeps its original bytes");
}

#[tokio::test]
async fn deletion_is_durable_and_frees_the_info_hash() {
    let dir = TempDir::new().unwrap();
    {
        let (store, _) = open(&dir);
        store.insert(torrent(2, 10)).await.unwrap();
        store.insert(torrent(3, 20)).await.unwrap();
        store.delete(&id(2)).await.unwrap();
        store.delete(&id(2)).await.unwrap();
        let mut again = torrent(2, 30);
        again.id = id(7);
        store.insert(again).await.unwrap();
    }
    let (store, stored) = open(&dir);
    drop(store);
    let ids: Vec<&TorrentId> = stored.iter().map(|torrent| &torrent.id).collect();
    assert_eq!(ids, [&id(3), &id(7)]);
    let orphans: i64 = rusqlite_count(&dir, "SELECT count(*) FROM torrent_metainfo");
    assert_eq!(orphans, 1, "the deleted torrent's file went with it");
}

/// Reads a count from a closed store's database file.
fn rusqlite_count(dir: &TempDir, sql: &str) -> i64 {
    // The open store holds the file's lock; this runs after it was dropped.
    let connection = rusqlite::Connection::open(dir.path().join(FILE_NAME)).unwrap();
    connection.query_row(sql, [], |row| row.get(0)).unwrap()
}

/// LIF-18: a second application cannot open the database in use.
#[tokio::test]
async fn a_second_store_cannot_open_the_same_database() {
    let dir = TempDir::new().unwrap();
    let (store, _) = open(&dir);
    assert!(matches!(
        Store::open(dir.path()),
        Err(StoreError::InUse { .. })
    ));
    store.close().await.unwrap();
    assert!(matches!(
        store.insert(torrent(1, 1)).await,
        Err(StoreError::Closed)
    ));
    let (_reopened, _) = open(&dir);
}

#[tokio::test]
async fn an_unsupported_schema_is_refused_without_changing_its_database() {
    let dir = tempfile::Builder::new()
        .prefix("store #% ")
        .tempdir()
        .unwrap();
    drop(open(&dir));
    let path = dir.path().join(FILE_NAME);
    let connection = rusqlite::Connection::open(&path).unwrap();
    let current: i32 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(current, 23, "a new database uses the latest schema");
    drop(connection);
    for unsupported in [-1, 0, 24, i32::MAX] {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .pragma_update(None, "user_version", unsupported)
            .unwrap();
        drop(connection);
        let before = std::fs::read(&path).unwrap();
        assert!(matches!(
            Store::open(dir.path()),
            Err(StoreError::UnsupportedSchema { found, supported })
                if found == unsupported && supported == current
        ));
        assert!(!dir.path().join(format!("{FILE_NAME}-wal")).exists());
        assert!(matches!(
            Store::existing_disk_torrent_ids(dir.path()),
            Err(StoreError::UnsupportedSchema { found, supported })
                if found == unsupported && supported == current
        ));
        for suffix in ["-wal", "-shm"] {
            assert!(!dir.path().join(format!("{FILE_NAME}{suffix}")).exists());
        }
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn upgrading_schema_22_defaults_the_memory_timeout_and_keeps_temporary_settings() {
    let dir = TempDir::new().unwrap();
    drop(open(&dir));
    let db = rusqlite::Connection::open(dir.path().join(FILE_NAME)).unwrap();
    db.execute_batch(&format!(
        "{UNDO_VERSION_23}
         INSERT OR REPLACE INTO settings (id, version, temporary_torrent_idle_timeout_seconds) VALUES (1, 7, 90);
         PRAGMA user_version = 22;"
    ))
    .unwrap();
    drop(db);
    let (_store, contents) = Store::open(dir.path()).unwrap();
    let explicit = contents.settings.explicit;
    assert_eq!(explicit.temporary_torrent_idle_timeout_seconds, Some(90));
    assert_eq!(explicit.memory_torrent_idle_timeout_seconds, None);
    assert_eq!(
        explicit.effective().memory_torrent_idle_timeout,
        std::time::Duration::from_secs(1800)
    );
}

#[tokio::test]
async fn upgrading_schema_20_keeps_data_and_revisions_and_expires_old_permits() {
    check_database_upgrade(20).await;
}

#[tokio::test]
async fn upgrading_schema_21_keeps_tracker_settings_and_progress() {
    check_database_upgrade(21).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn migration_preserves_unix_directory_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::Builder::new()
        .prefix(std::ffi::OsStr::from_bytes(b"migration-\xff"))
        .tempdir()
        .unwrap();
    check_upgrade_in(20, dir).await;
}

async fn check_database_upgrade(from: i32) {
    check_upgrade_in(from, TempDir::new().unwrap()).await;
}

async fn check_upgrade_in(from: i32, dir: TempDir) {
    let path = dir.path().join(FILE_NAME);
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .unwrap();
    connection
        .set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
    connection
        .execute_batch(include_str!("../src/schema20.sql"))
        .unwrap();
    let viewer = profile(1, "Alex");
    let file = FileId::derive(&["Film.mkv"]);
    let persisted = info_hash(1);
    let temporary = info_hash(2);
    let signing_key = SigningKey::new().unwrap();
    connection
        .execute(
            "INSERT INTO profiles (id, name, created_at_ns) VALUES (?1, 'Alex', 1001)",
            [viewer.id.as_str()],
        )
        .unwrap();
    connection.execute(
        "INSERT INTO torrents (id, info_hash, created_at_ns, desired_state, configuration_version,
                              storage_mode, desired_storage_mode, magnet_uri)
         VALUES (?1, ?2, 1, 'started', 1, 'disk', 'disk', ?3)",
        rusqlite::params![id(1).as_str(), persisted.as_bytes().as_slice(), torrent(1, 1).magnet_uri],
    ).unwrap();
    connection
        .execute(
            "INSERT INTO progress VALUES (?1, ?2, ?3, 3100, 5000, NULL, 9)",
            [viewer.id.as_str(), id(1).as_str(), file.as_str()],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO temporary_progress VALUES (?1, ?2, ?3, 2700, 5000, NULL, 9)",
            rusqlite::params![
                viewer.id.as_str(),
                temporary.as_bytes().as_slice(),
                file.as_str()
            ],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO settings (id, version, temporary_torrent_grace_seconds) VALUES (1, 7, 45)",
            [],
        )
        .unwrap();
    let trackers = if from == 21 {
        connection
            .execute_batch(
                "ALTER TABLE settings ADD COLUMN additional_trackers TEXT NOT NULL DEFAULT '[]';
                 PRAGMA user_version = 21;",
            )
            .unwrap();
        let configured = vec!["https://tracker.example/announce".to_owned()];
        connection
            .execute(
                "UPDATE settings SET additional_trackers = ?1 WHERE id = 1",
                [serde_json::to_string(&configured).unwrap()],
            )
            .unwrap();
        configured
    } else {
        Vec::new()
    };
    connection
        .execute(
            "INSERT INTO credentials (id, signing_key) VALUES (1, ?1)",
            [signing_key.as_bytes().as_slice()],
        )
        .unwrap();
    let old_permit = "a".repeat(32);
    for (hash, revision) in [(persisted, "b".repeat(32)), (temporary, "c".repeat(32))] {
        connection
            .execute(
                "INSERT INTO progress_write_permits VALUES (?1, ?2, ?3, ?4, ?5, 9)",
                rusqlite::params![
                    viewer.id.as_str(),
                    hash.as_bytes().as_slice(),
                    file.as_str(),
                    old_permit,
                    revision
                ],
            )
            .unwrap();
    }
    drop(connection);
    assert!(
        dir.path().join(format!("{FILE_NAME}-wal")).is_file(),
        "the schema and rows still have committed WAL frames"
    );

    assert_eq!(
        Store::existing_disk_torrent_ids(dir.path()).unwrap(),
        [id(1)].into()
    );
    let backup_path = dir.path().join(format!("{FILE_NAME}.v{from}.bak"));
    assert!(
        !backup_path.exists(),
        "setup only inspects the old database"
    );

    let (store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(contents.torrents[0].id, id(1));
    assert_eq!(contents.torrents[0].storage_mode, StorageMode::Disk);
    assert_eq!(contents.profiles, std::slice::from_ref(&viewer));
    assert_eq!(contents.progress[0].progress.position_ms, 3100);
    assert_eq!(contents.temporary_progress[0].progress.position_ms, 2700);
    assert_eq!(
        contents.settings.explicit.temporary_torrent_grace_seconds,
        Some(45)
    );
    assert_eq!(contents.settings.explicit.additional_trackers, trackers);
    assert_eq!(contents.credentials.key.as_bytes(), signing_key.as_bytes());
    for (torrent, hash, revision) in [(id(1), persisted, "b"), (id(2), temporary, "c")] {
        let key = ProgressRevisionKey {
            profile: viewer.id.clone(),
            info_hash: hash,
            file: file.clone(),
            torrent,
        };
        assert_eq!(
            store.progress_revision(key).await.unwrap(),
            revision.repeat(32)
        );
    }
    let new_temporary = info_hash(3);
    store
        .register_temporary_progress(new_temporary)
        .await
        .unwrap();
    let revision = |torrent| ProgressRevisionKey {
        profile: viewer.id.clone(),
        info_hash: new_temporary,
        file: file.clone(),
        torrent: id(torrent),
    };
    assert_eq!(
        store.progress_revision(revision(3)).await.unwrap(),
        store.progress_revision(revision(4)).await.unwrap(),
    );
    store.close().await.unwrap();

    let backup = rusqlite::Connection::open_with_flags(
        &backup_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert_eq!(
        backup
            .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
            .unwrap(),
        from
    );
    assert_eq!(
        backup
            .query_row(
                "SELECT permit FROM progress_write_permits LIMIT 1",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
        old_permit
    );
    drop(backup);
    let original = std::fs::read(&backup_path).unwrap();
    let migrated = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        migrated
            .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
            .unwrap(),
        23
    );
    let revisions = migrated
        .prepare("SELECT temporary FROM progress_revisions ORDER BY temporary")
        .unwrap()
        .query_map([], |row| row.get::<_, i32>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(revisions, [0, 1]);
    assert!(
        migrated
            .prepare("SELECT permit FROM progress_write_permits")
            .is_err()
    );
    drop(migrated);
    let (reopened, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(contents.progress[0].progress.position_ms, 3100);
    reopened.close().await.unwrap();
    assert_eq!(std::fs::read(backup_path).unwrap(), original);
}

#[tokio::test]
async fn a_failed_schema_20_migration_rolls_back_and_keeps_its_first_backup() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(FILE_NAME);
    let backup = dir.path().join(format!("{FILE_NAME}.v20.bak"));
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(include_str!("../src/schema20.sql"))
        .unwrap();
    connection
        .execute_batch("PRAGMA foreign_keys = OFF;
            INSERT INTO progress_write_permits VALUES ('missing', zeroblob(20), 'file', NULL, 'r', 0);")
        .unwrap();
    drop(connection);

    assert!(matches!(
        Store::open(dir.path()),
        Err(StoreError::Sqlite(_))
    ));
    let original = std::fs::read(&backup).unwrap();
    // An unchanged source still reaches the same migration on retry.
    assert!(matches!(
        Store::open(dir.path()),
        Err(StoreError::Sqlite(_))
    ));
    let connection = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        connection
            .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
            .unwrap(),
        20
    );
    assert!(
        connection
            .prepare("SELECT temporary FROM progress_revisions")
            .is_err()
    );
    assert!(
        connection
            .prepare("SELECT additional_trackers FROM settings")
            .is_err(),
        "the tracker schema change is rolled back with the ADR 21 changes"
    );
    connection
        .execute_batch("DELETE FROM progress_write_permits;")
        .unwrap();
    drop(connection);

    assert!(matches!(
        Store::open(dir.path()),
        Err(StoreError::MigrationBackup { .. })
    ));
    assert_eq!(std::fs::read(&backup).unwrap(), original);
    std::fs::rename(&backup, dir.path().join("failed.bak")).unwrap();
    let (store, _) = Store::open(dir.path()).unwrap();
    store.close().await.unwrap();
    let rollback = rusqlite::Connection::open(backup).unwrap();
    rollback
        .prepare("SELECT revision FROM progress_write_permits")
        .unwrap();
}

#[test]
fn an_empty_migration_backup_does_not_allow_the_source_to_be_upgraded() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(FILE_NAME);
    let backup = dir.path().join(format!("{FILE_NAME}.v20.bak"));
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(include_str!("../src/schema20.sql"))
        .unwrap();
    drop(connection);
    std::fs::write(&backup, []).unwrap();

    assert!(
        matches!(Store::open(dir.path()), Err(StoreError::MigrationBackup { path, .. }) if path == backup)
    );
    assert_eq!(std::fs::metadata(backup).unwrap().len(), 0);
    let connection = rusqlite::Connection::open(&path).unwrap();
    let version: i32 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 20);
}

#[test]
fn a_matching_version_with_the_wrong_layout_is_left_untouched() {
    for (version, schema, alter) in [
        (
            20,
            include_str!("../src/schema20.sql"),
            "ALTER TABLE settings DROP COLUMN temporary_torrent_idle_timeout_seconds",
        ),
        (20, include_str!("../src/schema20.sql"), "DROP TABLE runs"),
        (
            21,
            include_str!("../src/schema20.sql"),
            "ALTER TABLE settings ADD COLUMN additional_trackers TEXT NOT NULL DEFAULT 'bad'",
        ),
        (
            21,
            include_str!("../src/schema20.sql"),
            "ALTER TABLE settings ADD COLUMN additional_trackers TEXT NOT NULL DEFAULT '[]'; DROP INDEX profiles_kind_device_key",
        ),
        (
            23,
            include_str!("../src/schema.sql"),
            "CREATE TRIGGER surprise AFTER INSERT ON runs BEGIN DELETE FROM runs; END",
        ),
        (
            23,
            include_str!("../src/schema.sql"),
            "DROP INDEX progress_revisions_info_hash_idx; CREATE INDEX progress_revisions_info_hash_idx ON progress_revisions (file_id)",
        ),
        (
            20,
            include_str!("../src/schema20.sql"),
            "ALTER TABLE settings DROP COLUMN temporary_torrent_grace_seconds",
        ),
        (
            23,
            include_str!("../src/schema.sql"),
            "DROP INDEX torrent_progress_epochs_torrent_id_absent_since_ns_idx; ALTER TABLE torrent_progress_epochs DROP COLUMN absent_since_ns",
        ),
        (
            23,
            include_str!("../src/schema.sql"),
            "DELETE FROM progress_revision_epoch",
        ),
        (
            23,
            include_str!("../src/schema.sql"),
            "ALTER TABLE progress_revisions RENAME COLUMN revision TO obsolete",
        ),
        (
            20,
            include_str!("../src/schema20.sql"),
            "ALTER TABLE progress_write_permits DROP COLUMN revision;",
        ),
        (21, include_str!("../src/schema20.sql"), ""),
        (22, include_str!("../src/schema20.sql"), ""),
        (
            20,
            include_str!("../src/schema20.sql"),
            "ALTER TABLE progress_write_permits RENAME TO progress_old",
        ),
        (
            21,
            include_str!("../src/schema20.sql"),
            "ALTER TABLE settings ADD COLUMN additional_trackers TEXT NOT NULL DEFAULT '[]';
          ALTER TABLE progress_write_permits RENAME TO progress_old",
        ),
        (
            23,
            include_str!("../src/schema.sql"),
            "ALTER TABLE progress_revisions RENAME TO progress_old",
        ),
        (
            23,
            include_str!("../src/schema.sql"),
            "CREATE TABLE progress_unexpected (id INTEGER PRIMARY KEY)",
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(FILE_NAME);
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection.execute_batch(schema).unwrap();
        connection.execute_batch(alter).unwrap();
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .unwrap();
        connection
            .pragma_update(None, "user_version", version)
            .unwrap();
        drop(connection);
        let before = std::fs::read(&path).unwrap();
        for result in [
            Store::open(dir.path()).map(|_| ()),
            Store::existing_disk_torrent_ids(dir.path()).map(|_| ()),
        ] {
            assert!(
                matches!(result, Err(StoreError::IncompatibleSchema { version: found }) if found == version)
            );
        }
        for suffix in ["-wal", "-shm", ".v20.bak", ".v21.bak", ".v22.bak"] {
            assert!(!dir.path().join(format!("{FILE_NAME}{suffix}")).exists());
        }
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[tokio::test]
async fn setup_keeps_disk_ids_and_pending_mode_transitions() {
    let dir = TempDir::new().unwrap();
    let (store, _) = open(&dir);
    let disk_to_memory = StoredTorrent {
        storage_mode: StorageMode::Disk,
        ..torrent(2, 2)
    };
    for record in [torrent(1, 1), disk_to_memory, torrent(3, 3)] {
        store.insert(record).await.unwrap();
    }
    store.close().await.unwrap();
    assert_eq!(
        Store::existing_disk_torrent_ids(dir.path()).unwrap(),
        [id(2), id(3)].into()
    );
}

#[test]
fn an_unsupported_version_in_the_wal_leaves_the_database_and_wal_untouched() {
    let dir = TempDir::new().unwrap();
    drop(open(&dir));
    let path = dir.path().join(FILE_NAME);
    let before = std::fs::read(&path).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "write_unsupported_schema_to_wal", "--ignored"])
        .env("TORRPLAY_TEST_UNSUPPORTED_WAL", &path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let wal_path = dir.path().join(format!("{FILE_NAME}-wal"));
    let wal = std::fs::read(&wal_path).unwrap();
    assert!(
        !wal.is_empty(),
        "the child committed the version to the WAL"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(matches!(
        Store::open(dir.path()),
        Err(StoreError::UnsupportedSchema {
            found: i32::MAX,
            supported: 23
        })
    ));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(std::fs::read(&wal_path).unwrap(), wal);
    assert!(matches!(
        Store::existing_disk_torrent_ids(dir.path()),
        Err(StoreError::UnsupportedSchema {
            found: i32::MAX,
            supported: 23
        })
    ));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(std::fs::read(&wal_path).unwrap(), wal);
}

#[test]
#[ignore = "run by the WAL preservation test as its writing child"]
fn write_unsupported_schema_to_wal() {
    let Some(path) = std::env::var_os("TORRPLAY_TEST_UNSUPPORTED_WAL") else {
        return;
    };
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .unwrap();
    connection
        .pragma_update(None, "user_version", i32::MAX)
        .unwrap();
    // Simulate an exit after commit and before SQLite's close checkpoint.
    std::process::exit(0);
}

#[test]
fn a_hot_rollback_journal_leaves_both_files_untouched() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(FILE_NAME);
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "PRAGMA journal_mode = DELETE;
             PRAGMA user_version = 19;
             CREATE TABLE fixture (payload BLOB);
             WITH RECURSIVE rows(n) AS (VALUES(1) UNION ALL SELECT n + 1 FROM rows WHERE n < 128)
             INSERT INTO fixture SELECT zeroblob(4096) FROM rows;",
        )
        .unwrap();
    drop(connection);
    let committed = std::fs::read(&path).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "leave_hot_rollback_journal", "--ignored"])
        .env("TORRPLAY_TEST_HOT_JOURNAL", &path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let spilled = std::fs::read(&path).unwrap();
    assert_ne!(spilled, committed, "the child wrote uncommitted pages");
    let journal_path = dir.path().join(format!("{FILE_NAME}-journal"));
    let journal = std::fs::read(&journal_path).unwrap();
    assert!(journal.starts_with(&[0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]));
    assert!(matches!(
        Store::open(dir.path()),
        Err(StoreError::RollbackRecoveryRequired { path: actual }) if actual == path
    ));
    assert_eq!(std::fs::read(&path).unwrap(), spilled);
    assert_eq!(std::fs::read(&journal_path).unwrap(), journal);
}

#[test]
#[ignore = "run by the rollback preservation test as its writing child"]
fn leave_hot_rollback_journal() {
    let Some(path) = std::env::var_os("TORRPLAY_TEST_HOT_JOURNAL") else {
        return;
    };
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .execute_batch(
            "PRAGMA cache_size = 4;
             PRAGMA synchronous = FULL;
             BEGIN;
             UPDATE fixture SET payload = randomblob(4096);",
        )
        .unwrap();
    // Simulate an exit during a transaction after SQLite spills pages.
    std::process::exit(0);
}

#[tokio::test]
async fn an_inconsistent_row_fails_the_open() {
    let dir = TempDir::new().unwrap();
    drop(open(&dir));
    rusqlite::Connection::open(dir.path().join(FILE_NAME))
        .unwrap()
        .execute(
            "INSERT INTO torrents (id, info_hash, created_at_ns, desired_state,
                                   configuration_version, magnet_uri)
             VALUES ('trr_short', zeroblob(20), 1, 'started', 1, 'magnet:?')",
            [],
        )
        .unwrap();
    assert!(matches!(
        Store::open(dir.path()),
        Err(StoreError::Corrupt(detail)) if detail.contains("malformed ID")
    ));
}

#[tokio::test]
async fn a_failed_write_stores_nothing() {
    let dir = TempDir::new().unwrap();
    {
        let (store, _) = open(&dir);
        store.insert(torrent(1, 1)).await.unwrap();
        store.fail_writes(true);
        assert!(matches!(
            store.insert(torrent(2, 2)).await,
            Err(StoreError::Injected)
        ));
        assert!(matches!(
            store.delete(&id(1)).await,
            Err(StoreError::Injected)
        ));
        store.fail_writes(false);
        store.insert(torrent(3, 3)).await.unwrap();
    }
    let (_store, stored) = open(&dir);
    let ids: Vec<&TorrentId> = stored.iter().map(|torrent| &torrent.id).collect();
    assert_eq!(ids, [&id(1), &id(3)]);
}

#[tokio::test]
async fn settings_keep_explicit_values_and_their_version() {
    let dir = TempDir::new().unwrap();
    {
        let (store, contents) = Store::open(dir.path()).unwrap();
        assert_eq!(
            contents.settings,
            StoredSettings::default(),
            "a new database has every setting unset"
        );
        let stored = StoredSettings {
            explicit: Explicit {
                idle_reader_timeout_seconds: Some(0),
                torrent_peer_limit: Some(80),
                background_downloads_enabled: Some(false),
                ..Explicit::default()
            },
            version: 4,
        };
        store.set_settings(stored.clone()).await.unwrap();
        store
            .set_settings(StoredSettings {
                version: 5,
                ..stored
            })
            .await
            .unwrap();
    }
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(contents.settings.version, 5);
    assert_eq!(
        contents.settings.explicit.idle_reader_timeout_seconds,
        Some(0),
        "zero stays set"
    );
    assert_eq!(contents.settings.explicit.torrent_peer_limit, Some(80));
    assert_eq!(
        contents.settings.explicit.background_downloads_enabled,
        Some(false),
        "false stays set"
    );
    assert_eq!(
        contents.settings.explicit.piece_wait_timeout_seconds, None,
        "unset stays unset"
    );
}

#[tokio::test]
async fn a_version_1_database_is_copied_then_migrated() {
    let dir = TempDir::new().unwrap();
    {
        let (store, _) = open(&dir);
        store.insert(torrent(2, 10)).await.unwrap();
    }
    // A database as version 1 left it.
    {
        let connection = rusqlite::Connection::open(dir.path().join(FILE_NAME)).unwrap();
        connection
            .execute_batch(&format!(
                "{UNDO_VERSION_23} {UNDO_VERSION_21} {UNDO_VERSION_20} {UNDO_PROGRESS_TABLES} {UNDO_VERSION_18} {UNDO_VERSION_17} {UNDO_VERSION_16} {UNDO_VERSION_15} {UNDO_VERSION_14} {UNDO_VERSION_13} {UNDO_VERSION_12} {UNDO_VERSION_11} {UNDO_VERSION_10} {UNDO_VERSION_9} {UNDO_VERSION_8}
                 {UNDO_VERSION_7}
                 DROP TABLE settings;
                 ALTER TABLE torrents DROP COLUMN desired_storage_mode;
                 DROP TABLE runs;
                 PRAGMA user_version = 1;",
            ))
            .unwrap();
    }
    let (store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(contents.torrents, [torrent(2, 10)]);
    assert_eq!(contents.settings, StoredSettings::default());
    store
        .set_settings(StoredSettings {
            version: 2,
            ..StoredSettings::default()
        })
        .await
        .unwrap();
    drop(store);

    let backup = dir.path().join(format!("{FILE_NAME}.v1.bak"));
    let copy = rusqlite::Connection::open(&backup).unwrap();
    let version: u32 = copy
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 1, "the copy is the database before the migration");
    let torrents: i64 = copy
        .query_row("SELECT count(*) FROM torrents", [], |row| row.get(0))
        .unwrap();
    assert_eq!(torrents, 1);
    let modified = std::fs::metadata(&backup).unwrap().modified().unwrap();
    drop(copy);

    // A changed source cannot reuse or overwrite an earlier rollback copy.
    {
        let connection = rusqlite::Connection::open(dir.path().join(FILE_NAME)).unwrap();
        connection
            .execute_batch(&format!(
                "{UNDO_VERSION_23} {UNDO_VERSION_21} {UNDO_VERSION_20} {UNDO_PROGRESS_TABLES} {UNDO_VERSION_18} {UNDO_VERSION_17} {UNDO_VERSION_16} {UNDO_VERSION_15} {UNDO_VERSION_14} {UNDO_VERSION_13} {UNDO_VERSION_12} {UNDO_VERSION_11} {UNDO_VERSION_10} {UNDO_VERSION_9} {UNDO_VERSION_8}
                 {UNDO_VERSION_7}
                 DROP TABLE settings;
                 ALTER TABLE torrents DROP COLUMN desired_storage_mode;
                 DROP TABLE runs;
                 UPDATE torrents SET configuration_version = configuration_version + 1;
                 PRAGMA user_version = 1;",
            ))
            .unwrap();
    }
    assert!(matches!(
        Store::open(dir.path()),
        Err(StoreError::MigrationBackup { .. })
    ));
    assert_eq!(
        std::fs::metadata(&backup).unwrap().modified().unwrap(),
        modified,
        "an existing copy is not replaced"
    );
}

#[tokio::test]
async fn settings_from_version_2_keep_their_values_and_lack_the_cache_capacity() {
    let dir = TempDir::new().unwrap();
    {
        let (store, _) = open(&dir);
        store
            .set_settings(StoredSettings {
                explicit: Explicit {
                    piece_wait_timeout_seconds: Some(90),
                    ..Explicit::default()
                },
                version: 2,
            })
            .await
            .unwrap();
    }
    // A database as version 2 left it.
    {
        let connection = rusqlite::Connection::open(dir.path().join(FILE_NAME)).unwrap();
        connection
            .execute_batch(&format!(
                "{UNDO_VERSION_23} {UNDO_VERSION_21} {UNDO_VERSION_20} {UNDO_PROGRESS_TABLES} {UNDO_VERSION_18} {UNDO_VERSION_17} {UNDO_VERSION_16} {UNDO_VERSION_15} {UNDO_VERSION_14} {UNDO_VERSION_13} {UNDO_VERSION_12} {UNDO_VERSION_11} {UNDO_VERSION_10} {UNDO_VERSION_9} {UNDO_VERSION_8}
                 {UNDO_VERSION_7}
                 ALTER TABLE settings DROP COLUMN cache_capacity_bytes;
                 ALTER TABLE settings DROP COLUMN background_downloads;
                 ALTER TABLE torrents DROP COLUMN desired_storage_mode;
                 DROP TABLE runs;
                 PRAGMA user_version = 2;",
            ))
            .unwrap();
    }
    let (store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(
        contents.settings.explicit,
        Explicit {
            piece_wait_timeout_seconds: Some(90),
            ..Explicit::default()
        },
        "the cache capacity is unset, so it takes the current default"
    );
    let stored = StoredSettings {
        explicit: Explicit {
            cache_capacity_bytes: Some(64 << 30),
            ..contents.settings.explicit
        },
        version: 3,
    };
    store.set_settings(stored.clone()).await.unwrap();
    drop(store);
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(contents.settings, stored);
    assert!(dir.path().join(format!("{FILE_NAME}.v2.bak")).exists());
}

#[tokio::test]
async fn settings_from_version_5_lack_the_background_downloads_switch() {
    let dir = TempDir::new().unwrap();
    {
        let (store, _) = open(&dir);
        store
            .set_settings(StoredSettings {
                explicit: Explicit {
                    torrent_peer_limit: Some(20),
                    ..Explicit::default()
                },
                version: 2,
            })
            .await
            .unwrap();
    }
    // A database as version 5 left it.
    {
        let connection = rusqlite::Connection::open(dir.path().join(FILE_NAME)).unwrap();
        connection
            .execute_batch(&format!(
                "{UNDO_VERSION_23} {UNDO_VERSION_21} {UNDO_VERSION_20} {UNDO_PROGRESS_TABLES} {UNDO_VERSION_18} {UNDO_VERSION_17} {UNDO_VERSION_16} {UNDO_VERSION_15} {UNDO_VERSION_14} {UNDO_VERSION_13} {UNDO_VERSION_12} {UNDO_VERSION_11} {UNDO_VERSION_10} {UNDO_VERSION_9} {UNDO_VERSION_8}
                 {UNDO_VERSION_7}
                 ALTER TABLE settings DROP COLUMN background_downloads;
                 PRAGMA user_version = 5;",
            ))
            .unwrap();
    }
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(
        contents.settings.explicit,
        Explicit {
            torrent_peer_limit: Some(20),
            ..Explicit::default()
        },
        "the switch is unset, so it takes the current default"
    );
    assert!(dir.path().join(format!("{FILE_NAME}.v5.bak")).exists());
}

#[tokio::test]
async fn torrents_from_version_3_use_memory_storage() {
    let dir = TempDir::new().unwrap();
    {
        let (store, _) = open(&dir);
        store.insert(torrent(1, 10)).await.unwrap();
    }
    // A database as version 3 left it.
    {
        let connection = rusqlite::Connection::open(dir.path().join(FILE_NAME)).unwrap();
        connection
            .execute_batch(&format!(
                "{UNDO_VERSION_23} {UNDO_VERSION_21} {UNDO_VERSION_20} {UNDO_PROGRESS_TABLES} {UNDO_VERSION_18} {UNDO_VERSION_17} {UNDO_VERSION_16} {UNDO_VERSION_15} {UNDO_VERSION_14} {UNDO_VERSION_13} {UNDO_VERSION_12} {UNDO_VERSION_11} {UNDO_VERSION_10} {UNDO_VERSION_9} {UNDO_VERSION_8}
                 {UNDO_VERSION_7}
                 ALTER TABLE settings DROP COLUMN background_downloads;
                 ALTER TABLE torrents DROP COLUMN desired_storage_mode;
                 DROP TABLE runs;
                 PRAGMA user_version = 3;",
            ))
            .unwrap();
    }
    let (_store, stored) = open(&dir);
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].configuration.storage_mode(), StorageMode::Memory);
    assert_eq!(stored[0].storage_mode, StorageMode::Memory);
    assert!(dir.path().join(format!("{FILE_NAME}.v3.bak")).exists());
}

#[tokio::test]
async fn a_configured_storage_mode_is_stored_apart_from_the_one_in_effect() {
    let dir = TempDir::new().unwrap();
    {
        let (store, _) = open(&dir);
        let mut disk = torrent(2, 20);
        disk.configuration = disk.configuration.with_storage_mode(StorageMode::Disk);
        disk.storage_mode = StorageMode::Disk;
        store.insert(disk).await.unwrap();
    }
    let (store, stored) = open(&dir);
    assert_eq!(stored[0].configuration.storage_mode(), StorageMode::Disk);
    assert_eq!(stored[0].storage_mode, StorageMode::Disk);
    // A completed transition records the mode in effect alone.
    store
        .set_storage_mode(&stored[0].id, StorageMode::Memory)
        .await
        .unwrap();
    assert!(matches!(
        store.set_storage_mode(&id(99), StorageMode::Memory).await,
        Err(StoreError::UnknownTorrent)
    ));
    drop(store);
    let (_store, stored) = open(&dir);
    assert_eq!(stored[0].storage_mode, StorageMode::Memory);
    assert_eq!(stored[0].configuration.storage_mode(), StorageMode::Disk);
}

#[tokio::test]
async fn a_run_counts_as_clean_only_once_it_records_its_shutdown() {
    let dir = TempDir::new().unwrap();
    let (store, contents) = Store::open(dir.path()).unwrap();
    assert!(contents.clean_shutdown, "a new database has no unclean run");
    drop(store);
    let (store, contents) = Store::open(dir.path()).unwrap();
    assert!(
        !contents.clean_shutdown,
        "the run before ended without recording its shutdown"
    );
    store.record_clean_shutdown().await.unwrap();
    store.close().await.unwrap();
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert!(contents.clean_shutdown);
}

const CHILD: &str = "TORRPLAY_STORE_CHILD";

/// The writing child of the recovery test: inserts torrents with 64 KiB
/// torrent files, reporting each, until killed.
#[test]
#[ignore = "run by the recovery test as its writing child"]
fn child() {
    let Ok(path) = std::env::var(CHILD) else {
        return;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (store, contents) = Store::open(Path::new(&path)).unwrap();
        let stored = contents.torrents;
        let mut out = std::io::stdout();
        for n in (stored.len() as u32 * 2..).step_by(2) {
            let mut torrent = torrent(n, u64::from(n));
            torrent.metainfo = Some(vec![(n % 251) as u8; 64 * 1024]);
            store.insert(torrent).await.unwrap();
            writeln!(out, "inserted {}", n / 2 + 1).unwrap();
            out.flush().unwrap();
        }
    });
}

fn spawn(dir: &TempDir) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--ignored", "--nocapture"])
        .env(CHILD, dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// Reads the child's output until it reports an insert, and returns how many
/// it reported in all.
fn wait_for_insert(child: &mut Child) -> u64 {
    let mut reader = BufReader::new(child.stdout.as_mut().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(reader.read_line(&mut line).unwrap() > 0, "the child ended");
        if let Some(count) = line.trim().strip_prefix("inserted ") {
            return count.parse().unwrap();
        }
    }
}

/// LIF-17: a process killed between commits leaves whole torrents.
#[test]
fn inserts_killed_at_any_moment_leave_whole_torrents() {
    let dir = TempDir::new().unwrap();
    let mut stored_before = 0;
    for (round, delay_ms) in [0u64, 1, 3, 7, 11, 17, 23, 31].into_iter().enumerate() {
        let mut child = spawn(&dir);
        let reported = wait_for_insert(&mut child);
        std::thread::sleep(Duration::from_millis(delay_ms));
        child.kill().unwrap();
        child.wait().unwrap();

        let (store, contents) = Store::open(dir.path()).expect("the store opens after a kill");
        let stored = contents.torrents;
        drop(store);
        for torrent in &stored {
            let n = u32::from_be_bytes(torrent.info_hash.as_bytes()[..4].try_into().unwrap());
            let mut expected = self::torrent(n, u64::from(n));
            expected.metainfo = Some(vec![(n % 251) as u8; 64 * 1024]);
            assert_eq!(torrent, &expected, "round {round}: whole torrents only");
        }
        let count = stored.len() as u64;
        assert!(count >= reported, "round {round}: reported inserts survive");
        assert!(
            count >= stored_before,
            "round {round}: nothing stored is lost"
        );
        stored_before = count;
    }
}

fn library() -> Library {
    Library {
        title: Some("Example Film".into()),
        kind: Some(Kind::Movie),
        year: Some(2026),
        imdb_id: Some("tt0133093".into()),
        description: Some("Line one.\n\tLine two.".into()),
        categories: vec!["Movies".into(), "Kids".into()],
        genres: vec!["Comedy".into(), "Animation".into()],
    }
}

#[tokio::test]
async fn library_members_survive_a_reopen_in_order() {
    let dir = TempDir::new().unwrap();
    let mut created = torrent(1, 10);
    created.configuration = created.configuration.clone().with_library(library());
    let plain = torrent(2, 20);
    let mut changed = plain.configuration.clone();
    changed.set_library(Library {
        categories: vec!["Z".into(), "A".into(), "M".into()],
        ..Library::default()
    });
    let mut cleared = created.configuration.clone();
    cleared.set_library(Library::default());
    {
        let (store, _) = open(&dir);
        store.insert(created.clone()).await.unwrap();
        store.insert(plain.clone()).await.unwrap();
        store.set_configuration(&plain.id, &changed).await.unwrap();
    }
    {
        let (store, stored) = open(&dir);
        assert_eq!(stored[0], created, "set at creation");
        assert_eq!(stored[1].configuration, changed, "replaced, in order");
        store
            .set_configuration(&created.id, &cleared)
            .await
            .unwrap();
    }
    let (_store, stored) = open(&dir);
    assert_eq!(stored[0].configuration.library(), &Library::default());
    assert_eq!(stored[0].configuration.etag(), cleared.etag());
}

#[tokio::test]
async fn posters_are_stored_replaced_and_deleted_with_their_torrent() {
    let dir = TempDir::new().unwrap();
    let at = SystemTime::UNIX_EPOCH + Duration::from_nanos(1_700_000_000_000_000_007);
    let png = b"\x89PNG\r\n\x1a\nfirst".to_vec();
    let jpeg = vec![0xff, 0xd8, 0xff, 0xe0, 1, 2, 3];
    let first = ImageInfo::of(ImageType::Png, &png, at);
    let second = ImageInfo::of(ImageType::Jpeg, &jpeg, at + Duration::from_secs(1));
    {
        let (store, _) = open(&dir);
        store.insert(torrent(1, 10)).await.unwrap();
        store.insert(torrent(2, 20)).await.unwrap();
        assert_eq!(store.poster(&id(1)).await.unwrap(), None);
        store.set_poster(&id(1), &first, png.clone()).await.unwrap();
        store.set_poster(&id(2), &first, png.clone()).await.unwrap();
        assert_eq!(
            store.poster(&id(1)).await.unwrap(),
            Some((first.clone(), png.clone()))
        );
        store
            .set_poster(&id(1), &second, jpeg.clone())
            .await
            .unwrap();
        assert!(matches!(
            store.set_poster(&id(9), &first, png.clone()).await,
            Err(StoreError::UnknownTorrent)
        ));
        assert!(matches!(
            store.delete_poster(&id(9)).await,
            Err(StoreError::UnknownTorrent)
        ));
    }
    {
        let (store, stored) = open(&dir);
        assert_eq!(stored[0].poster.as_ref(), Some(&second), "the replacement");
        assert_eq!(stored[1].poster.as_ref(), Some(&first));
        assert_eq!(
            store.poster(&id(1)).await.unwrap(),
            Some((second.clone(), jpeg))
        );
        store.delete_poster(&id(1)).await.unwrap();
        store.delete_poster(&id(1)).await.unwrap();
        store.delete(&id(2)).await.unwrap();
    }
    let (store, stored) = open(&dir);
    assert_eq!(stored[0].poster, None);
    assert_eq!(store.poster(&id(1)).await.unwrap(), None);
    drop(store);
    assert_eq!(
        rusqlite_count(&dir, "SELECT count(*) FROM torrent_posters"),
        0,
        "the deleted torrent's poster went with it"
    );
}

#[tokio::test]
async fn torrents_from_version_6_have_empty_library_members() {
    let dir = TempDir::new().unwrap();
    let stored_torrent = torrent(1, 10);
    {
        let (store, _) = open(&dir);
        store.insert(stored_torrent.clone()).await.unwrap();
    }
    // A database as version 6 left it.
    {
        let connection = rusqlite::Connection::open(dir.path().join(FILE_NAME)).unwrap();
        connection
            .execute_batch(&format!(
                "{UNDO_VERSION_23} {UNDO_VERSION_21} {UNDO_VERSION_20} {UNDO_PROGRESS_TABLES} {UNDO_VERSION_18} {UNDO_VERSION_17} {UNDO_VERSION_16} {UNDO_VERSION_15} {UNDO_VERSION_14} {UNDO_VERSION_13} {UNDO_VERSION_12} {UNDO_VERSION_11} {UNDO_VERSION_10} {UNDO_VERSION_9} {UNDO_VERSION_8}
                 {UNDO_VERSION_7} PRAGMA user_version = 6;"
            ))
            .unwrap();
    }
    let (_store, stored) = open(&dir);
    assert_eq!(stored, [stored_torrent]);
    assert_eq!(stored[0].configuration.library(), &Library::default());
    assert!(dir.path().join(format!("{FILE_NAME}.v6.bak")).exists());
}

#[tokio::test]
async fn profiles_from_version_12_are_people_and_one_device_profile_is_kept() {
    let dir = TempDir::new().unwrap();
    let alex = profile(1, "Alex");
    {
        let (store, _) = open(&dir);
        store.insert_profile(&alex).await.unwrap();
    }
    // A database as version 12 left it.
    {
        let connection = rusqlite::Connection::open(dir.path().join(FILE_NAME)).unwrap();
        connection
            .execute_batch(&format!(
                "{UNDO_VERSION_23} {UNDO_VERSION_21} {UNDO_VERSION_20} {UNDO_PROGRESS_TABLES} {UNDO_VERSION_18} {UNDO_VERSION_17} {UNDO_VERSION_16} {UNDO_VERSION_15} {UNDO_VERSION_14} {UNDO_VERSION_13} PRAGMA user_version = 12;"
            ))
            .unwrap();
    }
    let devices = Profile {
        kind: ProfileKind::Device,
        ..profile(2, "Devices")
    };
    {
        let (store, contents) = Store::open(dir.path()).unwrap();
        assert_eq!(
            contents.profiles,
            std::slice::from_ref(&alex),
            "an existing profile is a person's"
        );
        store.insert_profile(&devices).await.unwrap();
        assert!(
            store
                .insert_profile(&Profile {
                    kind: ProfileKind::Device,
                    ..profile(3, "More devices")
                })
                .await
                .is_err(),
            "a second device profile is refused"
        );
    }
    let (_store, contents) = Store::open(dir.path()).unwrap();
    let mut profiles = contents.profiles;
    profiles.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(profiles, [alex, devices]);
}

/// PRG-11: title progress from version 13 starts empty, keeps the file
/// that played though no torrent is stored, and survives reopening; a save
/// that makes room deletes the title it replaces in the same write.
#[tokio::test]
async fn title_progress_is_stored_apart_from_torrents() {
    let dir = TempDir::new().unwrap();
    let alex = profile(1, "Alex");
    {
        let (store, _) = open(&dir);
        store.insert_profile(&alex).await.unwrap();
    }
    {
        let connection = rusqlite::Connection::open(dir.path().join(FILE_NAME)).unwrap();
        connection
            .execute_batch(&format!(
                "{UNDO_VERSION_23} {UNDO_VERSION_21} {UNDO_VERSION_20} {UNDO_PROGRESS_TABLES} {UNDO_VERSION_18} {UNDO_VERSION_17} {UNDO_VERSION_16} {UNDO_VERSION_15} {UNDO_VERSION_14} PRAGMA user_version = 13;"
            ))
            .unwrap();
    }
    let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
    let saved = |key: &str, secs, played| StoredTitleProgress {
        profile: alex.id.clone(),
        key: TitleKey::parse(key).unwrap(),
        progress: TitleProgress {
            progress: Progress {
                position_ms: 812_000,
                duration_ms: 2_760_000,
                viewed_at: None,
                updated_at: at(secs),
            },
            played,
        },
    };
    let played = Some((
        TorrentId::from_random_bytes([7; TORRENT_ID_RANDOM_BYTES]),
        FileId::derive(&["Episode.mkv"]),
    ));
    let episode = saved("tmdb-tv-1399-s1e2", 20, played);
    let movie = saved("tmdb-movie-603", 30, None);
    {
        let (store, contents) = Store::open(dir.path()).unwrap();
        assert!(contents.titles.is_empty());
        let first = saved("tmdb-tv-1399-s1e1", 10, None);
        store.set_title_progress(&first, None).await.unwrap();
        store.set_title_progress(&episode, None).await.unwrap();
        store
            .set_title_progress(&movie, Some(&first.key))
            .await
            .unwrap();
        assert!(matches!(
            store
                .set_title_progress(
                    &StoredTitleProgress {
                        profile: profile(9, "Nobody").id,
                        ..movie.clone()
                    },
                    None
                )
                .await,
            Err(StoreError::UnknownProfile)
        ));
    }
    let (store, contents) = Store::open(dir.path()).unwrap();
    let mut titles = contents.titles;
    titles.sort_by(|a, b| a.key.cmp(&b.key));
    assert_eq!(titles, [movie.clone(), episode.clone()]);
    store
        .delete_title_progress(&alex.id, &episode.key)
        .await
        .unwrap();
    drop(store);
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(contents.titles, [movie]);
}

/// TMP-11 and TMP-12: temporary torrents' progress survives reopening,
/// becomes the progress of the torrent a promotion stores in the same
/// write, and expires by when it was last saved.
#[tokio::test]
async fn temporary_progress_is_kept_by_info_hash() {
    let dir = TempDir::new().unwrap();
    let alex = profile(1, "Alex");
    let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
    let promoted = torrent(1, 1);
    let kept = |info_hash, file: &str, secs| StoredTemporaryProgress {
        profile: alex.id.clone(),
        info_hash,
        file: FileId::derive(&[file]),
        progress: Progress {
            position_ms: 30_000,
            duration_ms: 100_000,
            viewed_at: None,
            updated_at: at(secs),
        },
    };
    let film = kept(promoted.info_hash, "film.mkv", 20);
    let old = kept(InfoHashV1::from_bytes([9; 20]), "old.mkv", 10);
    let recent = kept(InfoHashV1::from_bytes([9; 20]), "recent.mkv", 30);
    {
        let (store, _) = open(&dir);
        store.insert_profile(&alex).await.unwrap();
        for progress in [&film, &old, &recent] {
            store.set_temporary_progress(progress).await.unwrap();
        }
    }
    let (store, contents) = Store::open(dir.path()).unwrap();
    let mut temporary = contents.temporary_progress;
    temporary.sort_by(|a, b| a.file.cmp(&b.file));
    let mut expected = vec![film.clone(), old.clone(), recent.clone()];
    expected.sort_by(|a, b| a.file.cmp(&b.file));
    assert_eq!(temporary, expected);

    store.promote(promoted.clone(), None).await.unwrap();
    store
        .expire_temporary_progress(at(15), at(20), Default::default())
        .await
        .unwrap();
    drop(store);
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(
        contents.temporary_progress,
        [recent],
        "promoted and expired rows are gone"
    );
    assert_eq!(
        contents.progress,
        [StoredProgress {
            profile: alex.id.clone(),
            torrent: promoted.id.clone(),
            file: film.file.clone(),
            progress: film.progress,
        }]
    );
    assert_eq!(contents.torrents.len(), 1);
}

fn profile(n: u8, name: &str) -> Profile {
    Profile {
        id: ProfileId::from_random_bytes([n; TORRENT_ID_RANDOM_BYTES]),
        name: name.into(),
        kind: ProfileKind::Person,
        created_at: SystemTime::UNIX_EPOCH + Duration::from_nanos(1_000 + u64::from(n)),
        avatar: None,
    }
}

#[tokio::test]
async fn profiles_progress_and_dismissals_survive_and_go_with_their_owners() {
    let dir = TempDir::new().unwrap();
    let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
    let alex = profile(1, "Alex");
    let sam = profile(2, "Sam");
    let file = FileId::derive(&["Film.mkv"]);
    let progress = |profile: &Profile, torrent: u32, position_ms| StoredProgress {
        profile: profile.id.clone(),
        torrent: id(torrent),
        file: file.clone(),
        progress: Progress {
            position_ms,
            duration_ms: 10_000,
            viewed_at: (position_ms == 0).then(|| at(4)),
            updated_at: at(5),
        },
    };
    let entry = UpNextEntryId::of_file(&id(1), &file);
    let dismissal = StoredDismissal {
        profile: alex.id.clone(),
        entry: entry.clone(),
        torrent: id(1),
        at: at(6),
    };
    let png = b"\x89PNG\r\n\x1a\navatar".to_vec();
    let avatar = ImageInfo::of(ImageType::Png, &png, at(7));
    {
        let (store, _) = open(&dir);
        store.insert(torrent(1, 10)).await.unwrap();
        store.insert(torrent(2, 20)).await.unwrap();
        store.insert_profile(&alex).await.unwrap();
        store.insert_profile(&sam).await.unwrap();
        assert!(
            store.insert_profile(&profile(3, "Alex")).await.is_err(),
            "names are unique"
        );
        store.rename_profile(&sam.id, "Sammy").await.unwrap();
        store
            .set_avatar(&alex.id, &avatar, png.clone())
            .await
            .unwrap();
        store
            .set_progress(&progress(&alex, 1, 2_500))
            .await
            .unwrap();
        store
            .set_progress(&progress(&alex, 1, 3_000))
            .await
            .unwrap();
        store.set_progress(&progress(&sam, 1, 0)).await.unwrap();
        store.set_progress(&progress(&alex, 2, 100)).await.unwrap();
        store.set_dismissal(&dismissal).await.unwrap();
        assert!(matches!(
            store
                .set_progress(&progress(&profile(9, "Nobody"), 1, 1))
                .await,
            Err(StoreError::UnknownProfile)
        ));
        assert!(matches!(
            store.set_progress(&progress(&alex, 9, 1)).await,
            Err(StoreError::UnknownTorrent)
        ));
        assert!(matches!(
            store
                .set_avatar(&profile(9, "Nobody").id, &avatar, png.clone())
                .await,
            Err(StoreError::UnknownProfile)
        ));
    }
    {
        let (store, contents) = Store::open(dir.path()).unwrap();
        let mut profiles = contents.profiles.clone();
        profiles.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(
            profiles,
            [
                Profile {
                    avatar: Some(avatar.clone()),
                    ..alex.clone()
                },
                Profile {
                    name: "Sammy".into(),
                    ..sam.clone()
                }
            ]
        );
        assert_eq!(contents.progress.len(), 3);
        assert!(
            contents.progress.contains(&progress(&alex, 1, 3_000)),
            "replaced"
        );
        assert!(contents.progress.contains(&progress(&sam, 1, 0)));
        assert_eq!(contents.dismissals, [dismissal]);
        assert_eq!(store.avatar(&alex.id).await.unwrap(), Some((avatar, png)));
        store
            .delete_progress(&alex.id, &id(2), &file, at(20))
            .await
            .unwrap();
        store.delete(&id(1)).await.unwrap();
        store.delete_profile(&sam.id).await.unwrap();
    }
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(contents.profiles.len(), 1);
    assert!(
        contents.progress.is_empty(),
        "each deletion took its progress"
    );
    assert!(
        contents.dismissals.is_empty(),
        "and the torrent its dismissals"
    );
}

#[tokio::test]
async fn a_version_7_database_gains_empty_profiles() {
    let dir = TempDir::new().unwrap();
    {
        let (store, _) = open(&dir);
        store.insert(torrent(1, 10)).await.unwrap();
    }
    // A database as version 7 left it.
    {
        let connection = rusqlite::Connection::open(dir.path().join(FILE_NAME)).unwrap();
        connection
            .execute_batch(&format!(
                "{UNDO_VERSION_23} {UNDO_VERSION_21} {UNDO_VERSION_20} {UNDO_PROGRESS_TABLES} {UNDO_VERSION_18} {UNDO_VERSION_17} {UNDO_VERSION_16} {UNDO_VERSION_15} {UNDO_VERSION_14} {UNDO_VERSION_13} {UNDO_VERSION_12} {UNDO_VERSION_11} {UNDO_VERSION_10} {UNDO_VERSION_9} {UNDO_VERSION_8} PRAGMA user_version = 7;"
            ))
            .unwrap();
    }
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(contents.torrents.len(), 1);
    assert!(contents.profiles.is_empty());
    assert!(dir.path().join(format!("{FILE_NAME}.v7.bak")).exists());
}

fn access_token(n: u8, expires_at: Option<SystemTime>) -> AccessToken {
    AccessToken {
        id: AccessTokenId::from_random_bytes([n; TORRENT_ID_RANDOM_BYTES]),
        name: format!("Device {n}"),
        scope: if n.is_multiple_of(2) {
            Scope::Api
        } else {
            Scope::Playback
        },
        created_at: SystemTime::UNIX_EPOCH + Duration::from_nanos(u64::from(n)),
        expires_at,
        last_used_at: None,
        digest: new_secret().unwrap().1,
    }
}

#[tokio::test]
async fn credentials_survive_a_reopen_and_keep_their_signing_key() {
    let dir = TempDir::new().unwrap();
    let (key, hash, laptop) = {
        let (store, contents) = Store::open(dir.path()).unwrap();
        assert_eq!(
            contents.credentials.password, None,
            "authentication starts off"
        );
        assert!(contents.credentials.tokens.is_empty());
        let hash = PasswordHash::new("correct horse").unwrap();
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        store.set_password(&hash, at, false).await.unwrap();
        let laptop = access_token(2, None);
        store.insert_access_token(&laptop, &[]).await.unwrap();
        let used = at + Duration::from_secs(60);
        store.touch_access_token(&laptop.id, used).await.unwrap();
        let laptop = AccessToken {
            last_used_at: Some(used),
            ..laptop
        };
        (contents.credentials.key, (hash, at), laptop)
    };
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(contents.credentials.key, key, "the key is drawn once");
    assert_eq!(contents.credentials.password, Some(hash));
    assert!(
        contents
            .credentials
            .password
            .unwrap()
            .0
            .verify("correct horse"),
        "the hash verifies after a reopen"
    );
    assert_eq!(contents.credentials.tokens, [laptop]);
}

#[tokio::test]
async fn a_version_15_database_keeps_its_tokens_and_takes_metrics_tokens() {
    let dir = TempDir::new().unwrap();
    let (laptop, television) = (access_token(2, None), access_token(3, None));
    {
        let (store, _) = Store::open(dir.path()).unwrap();
        store.insert_access_token(&laptop, &[]).await.unwrap();
        store.insert_access_token(&television, &[]).await.unwrap();
    }
    {
        let connection = rusqlite::Connection::open(dir.path().join(FILE_NAME)).unwrap();
        connection
            .execute_batch(&format!(
                "{UNDO_VERSION_23} {UNDO_VERSION_21} {UNDO_VERSION_20} {UNDO_PROGRESS_TABLES} {UNDO_VERSION_18} {UNDO_VERSION_17} {UNDO_VERSION_16} PRAGMA user_version = 15;"
            ))
            .unwrap();
        let refused = connection.execute(
            "UPDATE access_tokens SET scope = 'metrics' WHERE id = ?1",
            [laptop.id.as_str()],
        );
        assert!(refused.is_err(), "version 15 has no metrics scope");
    }
    let scraper = AccessToken {
        scope: Scope::Metrics,
        ..access_token(4, None)
    };
    {
        let (store, contents) = Store::open(dir.path()).unwrap();
        assert_eq!(
            contents.credentials.tokens,
            [laptop.clone(), television.clone()]
        );
        store.insert_access_token(&scraper, &[]).await.unwrap();
    }
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(contents.credentials.tokens, [laptop, television, scraper]);
}

#[tokio::test]
async fn expired_access_tokens_are_deleted_on_open_and_on_insert() {
    let dir = TempDir::new().unwrap();
    let past = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
    let future = SystemTime::now() + Duration::from_secs(3600);
    {
        let (store, _) = open(&dir);
        store
            .insert_access_token(&access_token(1, Some(past)), &[])
            .await
            .unwrap();
        store
            .insert_access_token(&access_token(2, Some(past)), &[])
            .await
            .unwrap();
        let renewed = access_token(3, Some(future));
        store
            .insert_access_token(&renewed, &[access_token(2, None).id])
            .await
            .unwrap();
    }
    assert_eq!(
        rusqlite_count(&dir, "SELECT count(*) FROM access_tokens"),
        2,
        "the insert deleted the expired token it was given"
    );
    let (store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(
        contents.credentials.tokens,
        [access_token(3, Some(future))].map(|token| AccessToken {
            digest: contents.credentials.tokens[0].digest,
            ..token
        })
    );
    drop(store);
    assert_eq!(
        rusqlite_count(&dir, "SELECT count(*) FROM access_tokens"),
        1
    );
}

#[tokio::test]
async fn revoking_and_removing_the_password_delete_every_access_token() {
    let dir = TempDir::new().unwrap();
    let hash = PasswordHash::new("correct horse").unwrap();
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let new_key = SigningKey::new().unwrap();
    {
        let (store, _) = open(&dir);
        store.set_password(&hash, at, false).await.unwrap();
        store
            .insert_access_token(&access_token(2, None), &[])
            .await
            .unwrap();
        store.set_password(&hash, at, true).await.unwrap();
    }
    let (store, contents) = Store::open(dir.path()).unwrap();
    assert!(
        contents.credentials.tokens.is_empty(),
        "the change revoked them"
    );
    assert!(contents.credentials.password.is_some());
    drop(store);
    {
        let (store, _) = open(&dir);
        store
            .insert_access_token(&access_token(4, None), &[])
            .await
            .unwrap();
        store
            .delete_access_token(&access_token(4, None).id)
            .await
            .unwrap();
        store
            .insert_access_token(&access_token(6, None), &[])
            .await
            .unwrap();
        store.remove_password(&new_key).await.unwrap();
    }
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(contents.credentials.password, None);
    assert!(contents.credentials.tokens.is_empty());
    assert_eq!(contents.credentials.key, new_key);
}

#[tokio::test]
async fn a_version_8_database_gains_credentials_without_a_password() {
    let dir = TempDir::new().unwrap();
    {
        let (store, _) = open(&dir);
        store.insert(torrent(1, 10)).await.unwrap();
    }
    {
        let connection = rusqlite::Connection::open(dir.path().join(FILE_NAME)).unwrap();
        connection
            .execute_batch(&format!(
                "{UNDO_VERSION_23} {UNDO_VERSION_21} {UNDO_VERSION_20} {UNDO_PROGRESS_TABLES} {UNDO_VERSION_18} {UNDO_VERSION_17} {UNDO_VERSION_16} {UNDO_VERSION_15} {UNDO_VERSION_14} {UNDO_VERSION_13} {UNDO_VERSION_12} {UNDO_VERSION_11} {UNDO_VERSION_10} {UNDO_VERSION_9} PRAGMA user_version = 8;"
            ))
            .unwrap();
    }
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(contents.torrents.len(), 1);
    assert_eq!(contents.credentials.password, None);
    assert!(dir.path().join(format!("{FILE_NAME}.v8.bak")).exists());
}

#[tokio::test]
async fn the_media_server_keeps_its_uuid_and_switch() {
    let dir = TempDir::new().unwrap();
    let udn = {
        let (store, contents) = Store::open(dir.path()).unwrap();
        assert!(!contents.settings.explicit.effective().dlna_enabled);
        store
            .set_settings(StoredSettings {
                explicit: Explicit {
                    dlna_enabled: Some(true),
                    ..Explicit::default()
                },
                version: 2,
            })
            .await
            .unwrap();
        contents.media_server_udn
    };
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(contents.media_server_udn, udn, "the UUID is drawn once");
    assert_eq!(contents.settings.explicit.dlna_enabled, Some(true));
}

#[tokio::test]
async fn a_version_9_database_gains_the_media_server_switch_unset() {
    let dir = TempDir::new().unwrap();
    drop(open(&dir));
    {
        let connection = rusqlite::Connection::open(dir.path().join(FILE_NAME)).unwrap();
        connection
            .execute_batch(&format!(
                "{UNDO_VERSION_23} {UNDO_VERSION_21} {UNDO_VERSION_20} {UNDO_PROGRESS_TABLES} {UNDO_VERSION_18} {UNDO_VERSION_17} {UNDO_VERSION_16} {UNDO_VERSION_15} {UNDO_VERSION_14} {UNDO_VERSION_13} {UNDO_VERSION_12} {UNDO_VERSION_11} {UNDO_VERSION_10} PRAGMA user_version = 9;"
            ))
            .unwrap();
    }
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(contents.settings.explicit.dlna_enabled, None);
    assert_eq!(contents.media_server_udn.len(), 36);
}

#[tokio::test]
async fn the_name_dht_and_log_settings_survive_a_restart() {
    let dir = TempDir::new().unwrap();
    let explicit = Explicit {
        memory_torrent_idle_timeout_seconds: Some(0),
        temporary_torrent_idle_timeout_seconds: Some(60),
        temporary_torrent_grace_seconds: Some(0),
        temporary_torrent_limit: Some(1),
        dlna_name: Some("Кино: living room".into()),
        dht_enabled: Some(false),
        log_level: Some(LogLevel::Trace),
        ..Explicit::default()
    };
    {
        let (store, contents) = Store::open(dir.path()).unwrap();
        assert_eq!(contents.settings.explicit, Explicit::default());
        store
            .set_settings(StoredSettings {
                explicit: explicit.clone(),
                version: 2,
            })
            .await
            .unwrap();
    }
    let (store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(
        contents.settings.explicit, explicit,
        "explicit false is kept"
    );
    store
        .set_settings(StoredSettings {
            explicit: Explicit::default(),
            version: 3,
        })
        .await
        .unwrap();
    drop(store);
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(
        contents.settings.explicit,
        Explicit::default(),
        "unset again"
    );
}

#[tokio::test]
async fn a_version_10_database_gains_the_new_settings_unset() {
    let dir = TempDir::new().unwrap();
    {
        let (store, _) = Store::open(dir.path()).unwrap();
        store
            .set_settings(StoredSettings {
                explicit: Explicit {
                    dlna_enabled: Some(true),
                    torrent_peer_limit: Some(7),
                    ..Explicit::default()
                },
                version: 4,
            })
            .await
            .unwrap();
    }
    {
        let connection = rusqlite::Connection::open(dir.path().join(FILE_NAME)).unwrap();
        connection
            .execute_batch(&format!(
                "{UNDO_VERSION_23} {UNDO_VERSION_21} {UNDO_VERSION_20} {UNDO_PROGRESS_TABLES} {UNDO_VERSION_18} {UNDO_VERSION_17} {UNDO_VERSION_16} {UNDO_VERSION_15} {UNDO_VERSION_14} {UNDO_VERSION_13} {UNDO_VERSION_12} {UNDO_VERSION_11} PRAGMA user_version = 10;"
            ))
            .unwrap();
    }
    let (_store, contents) = Store::open(dir.path()).unwrap();
    let explicit = &contents.settings.explicit;
    assert_eq!(explicit.dlna_enabled, Some(true));
    assert_eq!(explicit.torrent_peer_limit, Some(7));
    assert_eq!(
        (
            explicit.dlna_name.as_deref(),
            explicit.dht_enabled,
            explicit.log_level
        ),
        (None, None, None)
    );
    assert_eq!(contents.settings.version, 4);
}

/// A version 17 database keeps its settings, torrent files, temporary
/// progress, dismissals, and access tokens under the names version 18 gives
/// them, and a temporary progress row whose info hash is not hexadecimal
/// fails the migration instead of being dropped.
#[tokio::test]
async fn a_version_17_database_takes_the_contract_names() {
    let dir = TempDir::new().unwrap();
    let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
    let alex = profile(1, "Alex");
    let upload = torrent(2, 10);
    let file = FileId::derive(&["Film.mkv"]);
    let temporary = StoredTemporaryProgress {
        profile: alex.id.clone(),
        info_hash: InfoHashV1::from_bytes([0xab; 20]),
        file: file.clone(),
        progress: Progress {
            position_ms: 30_000,
            duration_ms: 100_000,
            viewed_at: None,
            updated_at: at(20),
        },
    };
    let dismissal = StoredDismissal {
        profile: alex.id.clone(),
        entry: UpNextEntryId::of_file(&upload.id, &file),
        torrent: upload.id.clone(),
        at: at(30),
    };
    let settings = StoredSettings {
        explicit: Explicit {
            idle_reader_timeout_seconds: Some(7),
            idle_reader_limit: Some(3),
            torrent_idle_reader_limit: Some(2),
            temporary_torrent_limit: Some(4),
            background_downloads_enabled: Some(false),
            ..Explicit::default()
        },
        version: 2,
    };
    let laptop = access_token(2, None);
    {
        let (store, _) = Store::open(dir.path()).unwrap();
        store.insert(upload.clone()).await.unwrap();
        store.insert_profile(&alex).await.unwrap();
        store.set_temporary_progress(&temporary).await.unwrap();
        store.set_dismissal(&dismissal).await.unwrap();
        store.set_settings(settings.clone()).await.unwrap();
        store.insert_access_token(&laptop, &[]).await.unwrap();
    }
    let path = dir.path().join(FILE_NAME);
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(&format!(
                "{UNDO_VERSION_23} {UNDO_VERSION_21} {UNDO_VERSION_20} {UNDO_PROGRESS_TABLES} {UNDO_VERSION_18} PRAGMA user_version = 17;"
            ))
            .unwrap();
        let hex: String = connection
            .query_row("SELECT info_hash FROM temporary_progress", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(hex, "ab".repeat(20), "version 17 stores hexadecimal text");
    }
    {
        let (_store, contents) = Store::open(dir.path()).unwrap();
        assert_eq!(contents.settings, settings);
        assert_eq!(
            contents.temporary_progress,
            std::slice::from_ref(&temporary)
        );
        assert_eq!(contents.dismissals, [dismissal]);
        assert_eq!(contents.torrents.len(), 1);
        assert_eq!(contents.torrents[0].metainfo, upload.metainfo);
        assert_eq!(contents.credentials.tokens.len(), 1);
        assert_eq!(contents.credentials.tokens[0].id, laptop.id);
    }
    let connection = rusqlite::Connection::open(&path).unwrap();
    let (kind, tokens): (String, String) = connection
        .query_row(
            "SELECT (SELECT typeof(info_hash) FROM temporary_progress),
                    (SELECT sql FROM sqlite_schema WHERE name = 'access_tokens')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(kind, "blob");
    assert!(
        tokens.contains("access_tokens_secret_digest_key") && !tokens.contains("_v16_"),
        "{tokens}"
    );

    connection
        .execute_batch(&format!(
            "{UNDO_VERSION_23} {UNDO_VERSION_21} {UNDO_VERSION_20} {UNDO_PROGRESS_TABLES} {UNDO_VERSION_18}
             INSERT INTO temporary_progress VALUES
                 ('{}', 'not hexadecimal', 'fil_x', 0, 1, NULL, 0);
             PRAGMA user_version = 17;",
            alex.id.as_str()
        ))
        .unwrap();
    drop(connection);
    assert!(Store::open(dir.path()).is_err(), "a damaged row fails it");
    let version: u32 = rusqlite::Connection::open(&path)
        .unwrap()
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 17, "the failed migration left version 17");
}

/// The records two stores hold for the backup tests: torrent `n` with a
/// poster, and a profile with an avatar and progress in it.
fn backed_up(n: u32, name: &str) -> (StoredTorrent, Profile, StoredProgress, Vec<u8>) {
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let bytes = format!("\u{89}PNG\r\n\u{1a}\nimage {n}").into_bytes();
    let image = ImageInfo::of(ImageType::Png, &bytes, at);
    let torrent = StoredTorrent {
        poster: Some(image.clone()),
        ..torrent(n, u64::from(n))
    };
    let profile = Profile {
        avatar: Some(image),
        ..profile(u8::try_from(n).unwrap(), name)
    };
    let progress = StoredProgress {
        profile: profile.id.clone(),
        torrent: torrent.id.clone(),
        file: FileId::derive(&["Film.mkv"]),
        progress: Progress {
            position_ms: 1_500,
            duration_ms: 10_000,
            viewed_at: None,
            updated_at: at,
        },
    };
    (torrent, profile, progress, bytes)
}

#[tokio::test]
async fn a_snapshot_holds_the_records_as_they_were() {
    let dir = TempDir::new().unwrap();
    let (store, _) = open(&dir);
    let (backed, profile, progress, bytes) = backed_up(1, "Alex");
    let poster = backed.poster.clone().unwrap();
    store
        .insert(StoredTorrent {
            poster: None,
            ..backed.clone()
        })
        .await
        .unwrap();
    store
        .set_poster(&backed.id, &poster, bytes.clone())
        .await
        .unwrap();
    store
        .insert_profile(&Profile {
            avatar: None,
            ..profile.clone()
        })
        .await
        .unwrap();
    store
        .set_avatar(&profile.id, &poster, bytes.clone())
        .await
        .unwrap();
    store.set_progress(&progress).await.unwrap();
    let settings = StoredSettings {
        explicit: Explicit {
            torrent_peer_limit: Some(80),
            ..Explicit::default()
        },
        version: 2,
    };
    store.set_settings(settings.clone()).await.unwrap();

    let path = dir.path().join("backup-1.tmp");
    store.snapshot(&path).await.unwrap();
    // The store goes on, and the snapshot keeps what it held.
    store.insert(torrent(2, 20)).await.unwrap();
    let (snapshot, contents) = Snapshot::open(&path).unwrap();
    assert_eq!(contents.torrents, vec![backed.clone()]);
    assert_eq!(contents.profiles, vec![profile.clone()]);
    assert_eq!(contents.progress, vec![progress]);
    assert_eq!(contents.settings, settings);
    assert_eq!(snapshot.poster(&backed.id).unwrap(), Some(bytes.clone()));
    assert_eq!(snapshot.avatar(&profile.id).unwrap(), Some(bytes));
    assert_eq!(
        snapshot.poster(&id(2)).unwrap(),
        None,
        "taken before torrent 2"
    );
    assert!(
        store.snapshot(&path).await.is_err(),
        "a snapshot never overwrites a file"
    );
}

#[tokio::test]
async fn a_restore_keeps_stale_progress_revisions_invalid_after_reopening() {
    let dir = TempDir::new().unwrap();
    let torrent = torrent(1, 10);
    let profile = profile(1, "Alex");
    let file = FileId::derive(&["Film.mkv"]);
    let key = || ProgressRevisionKey {
        profile: profile.id.clone(),
        info_hash: torrent.info_hash,
        file: file.clone(),
        torrent: torrent.id.clone(),
    };
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(60);
    let (store, _) = open(&dir);
    store.insert(torrent.clone()).await.unwrap();
    store.insert_profile(&profile).await.unwrap();
    let before_save = store.progress_revision(key()).await.unwrap();
    store
        .set_progress(&StoredProgress {
            profile: profile.id.clone(),
            torrent: torrent.id.clone(),
            file: file.clone(),
            progress: Progress {
                position_ms: 1_000,
                duration_ms: 10_000,
                viewed_at: None,
                updated_at: now,
            },
        })
        .await
        .unwrap();
    assert_ne!(store.progress_revision(key()).await.unwrap(), before_save);

    store
        .replace(Replacement {
            torrents: vec![torrent.clone()],
            settings: StoredSettings::default(),
            profiles: vec![profile.clone()],
            progress: Vec::new(),
            titles: Vec::new(),
            temporary_progress: Vec::new(),
            dismissals: Vec::new(),
            images: Box::new(|_| unreachable!("the backup has no images")),
        })
        .await
        .unwrap();
    let restored = store.progress_revision(key()).await.unwrap();
    assert_ne!(restored, before_save);
    store.close().await.unwrap();

    let (store, contents) = Store::open(dir.path()).unwrap();
    assert!(contents.progress.is_empty());
    assert_eq!(store.progress_revision(key()).await.unwrap(), restored);
    store.close().await.unwrap();
}

#[tokio::test]
async fn expiring_progress_does_not_restart_retention_for_an_absent_torrent() {
    let dir = TempDir::new().unwrap();
    let (store, _) = open(&dir);
    let profile = profile(1, "Alex");
    store.insert_profile(&profile).await.unwrap();
    let at = |day| SystemTime::UNIX_EPOCH + Duration::from_secs(day * 86400_u64);
    let key = ProgressRevisionKey {
        profile: profile.id.clone(),
        info_hash: info_hash(1),
        file: FileId::derive(&["Film.mkv"]),
        torrent: id(1),
    };
    store
        .register_temporary_progress(key.info_hash)
        .await
        .unwrap();
    store
        .set_temporary_progress(&StoredTemporaryProgress {
            profile: profile.id.clone(),
            info_hash: key.info_hash,
            file: key.file.clone(),
            progress: Progress {
                position_ms: 1_000,
                duration_ms: 10_000,
                viewed_at: None,
                updated_at: at(30),
            },
        })
        .await
        .unwrap();
    store
        .expire_temporary_progress(at(1), at(31), Default::default())
        .await
        .unwrap();
    store
        .expire_temporary_progress(at(32), at(62), Default::default())
        .await
        .unwrap();
    assert_eq!(store.retained_temporary_revision(key).await.unwrap(), None);
    store.close().await.unwrap();
}

#[tokio::test]
async fn only_absent_temporary_revisions_without_progress_need_pruning() {
    let dir = TempDir::new().unwrap();
    let (store, _) = open(&dir);
    let profile = profile(1, "Alex");
    store.insert_profile(&profile).await.unwrap();
    let file = FileId::derive(&["Film.mkv"]);
    let key = |n| ProgressRevisionKey {
        profile: profile.id.clone(),
        info_hash: info_hash(n),
        file: file.clone(),
        torrent: id(n),
    };
    let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
    for n in [1, 2, 3] {
        store
            .register_temporary_progress(info_hash(n))
            .await
            .unwrap();
    }
    store
        .expire_temporary_progress(at(0), at(10), Default::default())
        .await
        .unwrap();
    store.promote(torrent(1, 1), None).await.unwrap();
    store
        .set_temporary_progress(&StoredTemporaryProgress {
            profile: profile.id.clone(),
            info_hash: info_hash(2),
            file: file.clone(),
            progress: Progress {
                position_ms: 1_000,
                duration_ms: 10_000,
                viewed_at: None,
                updated_at: at(25),
            },
        })
        .await
        .unwrap();
    let persisted = store.progress_revision(key(1)).await.unwrap();
    let retained = store.progress_revision(key(2)).await.unwrap();
    let had = store.progress_revision(key(3)).await.unwrap();
    let changed_key = || ProgressRevisionKey {
        torrent: id(4),
        ..key(3)
    };
    assert_eq!(store.progress_revision(changed_key()).await.unwrap(), had);
    assert!(
        store
            .has_prunable_progress_revisions(at(30), Default::default())
            .await
            .unwrap()
    );
    store
        .expire_temporary_progress(at(20), at(35), [info_hash(3)].into())
        .await
        .unwrap();
    assert_eq!(store.progress_revision(changed_key()).await.unwrap(), had);
    store
        .expire_temporary_progress(at(20), at(35), Default::default())
        .await
        .unwrap();
    assert!(
        !store
            .has_prunable_progress_revisions(at(30), Default::default())
            .await
            .unwrap()
    );
    assert_ne!(store.progress_revision(changed_key()).await.unwrap(), had);
    assert_eq!(store.progress_revision(key(1)).await.unwrap(), persisted);

    // The older epoch expired, but the newer progress and its receipt did not.
    // An independent persisted add must still defer a retry of that receipt.
    let independent = torrent(2, 2);
    store.insert(independent.clone()).await.unwrap();
    assert_ne!(store.progress_revision(key(2)).await.unwrap(), retained);
    assert_eq!(
        store.retained_temporary_revision(key(2)).await.unwrap(),
        Some(retained.clone())
    );
    store.delete(&independent.id).await.unwrap();
    store
        .register_temporary_progress(info_hash(2))
        .await
        .unwrap();
    assert_eq!(store.progress_revision(key(2)).await.unwrap(), retained);
    store.close().await.unwrap();
}

#[tokio::test]
async fn a_deleted_profile_has_no_revision() {
    let dir = TempDir::new().unwrap();
    let (store, _) = open(&dir);
    let torrent = torrent(1, 10);
    let profile = profile(1, "Alex");
    let key = || ProgressRevisionKey {
        profile: profile.id.clone(),
        info_hash: torrent.info_hash,
        file: FileId::derive(&["Film.mkv"]),
        torrent: torrent.id.clone(),
    };
    store.insert(torrent.clone()).await.unwrap();
    store.insert_profile(&profile).await.unwrap();
    store.delete_profile(&profile.id).await.unwrap();

    assert!(matches!(
        store.progress_revision(key()).await,
        Err(StoreError::UnknownProfile)
    ));
    store.close().await.unwrap();
}

#[tokio::test]
async fn a_replacement_takes_the_place_of_every_record_but_the_credentials() {
    let dir = TempDir::new().unwrap();
    let (old_torrent, old_profile, old_progress, _) = backed_up(1, "Sam");
    let (torrent, profile, progress, bytes) = backed_up(2, "Alex");
    let token = access_token(2, None);
    let (udn, key) = {
        let (store, contents) = Store::open(dir.path()).unwrap();
        store
            .insert(StoredTorrent {
                poster: None,
                ..old_torrent
            })
            .await
            .unwrap();
        store
            .insert_profile(&Profile {
                avatar: None,
                ..old_profile
            })
            .await
            .unwrap();
        store.set_progress(&old_progress).await.unwrap();
        store.insert_access_token(&token, &[]).await.unwrap();
        let read = bytes.clone();
        store
            .replace(Replacement {
                torrents: vec![torrent.clone()],
                settings: StoredSettings {
                    explicit: Explicit {
                        dlna_enabled: Some(true),
                        ..Explicit::default()
                    },
                    version: 5,
                },
                profiles: vec![profile.clone()],
                progress: vec![progress.clone()],
                titles: Vec::new(),
                temporary_progress: Vec::new(),
                dismissals: Vec::new(),
                images: Box::new(move |_| Ok(read.clone())),
            })
            .await
            .unwrap();
        assert_eq!(store.poster(&torrent.id).await.unwrap().unwrap().1, bytes);
        assert_eq!(store.avatar(&profile.id).await.unwrap().unwrap().1, bytes);
        (contents.media_server_udn, contents.credentials.key)
    };
    let (_store, contents) = Store::open(dir.path()).unwrap();
    assert_eq!(contents.torrents, vec![torrent]);
    assert_eq!(contents.profiles, vec![profile]);
    assert_eq!(contents.progress, vec![progress]);
    assert_eq!(contents.settings.version, 5);
    assert_eq!(contents.settings.explicit.dlna_enabled, Some(true));
    assert_eq!(contents.media_server_udn, udn, "the UDN stays");
    assert_eq!(contents.credentials.key, key, "the key stays");
    assert_eq!(contents.credentials.tokens, vec![token], "the tokens stay");
}

#[tokio::test]
async fn a_replacement_whose_image_cannot_be_read_changes_nothing() {
    let dir = TempDir::new().unwrap();
    let (old, _, _, _) = backed_up(1, "Sam");
    let (torrent, _, _, _) = backed_up(2, "Alex");
    {
        let (store, _) = open(&dir);
        store
            .insert(StoredTorrent {
                poster: None,
                ..old.clone()
            })
            .await
            .unwrap();
        let failed = store
            .replace(Replacement {
                torrents: vec![torrent],
                settings: StoredSettings::default(),
                profiles: Vec::new(),
                progress: Vec::new(),
                titles: Vec::new(),
                temporary_progress: Vec::new(),
                dismissals: Vec::new(),
                images: Box::new(|_| Err(std::io::Error::other("the archive ended"))),
            })
            .await;
        assert!(matches!(failed, Err(StoreError::Image(_))), "{failed:?}");
    }
    let (_store, torrents) = open(&dir);
    assert_eq!(
        torrents,
        vec![StoredTorrent {
            poster: None,
            ..old
        }]
    );
}

/// The environment variable that makes [`replacing_child`] run.
const REPLACING_CHILD: &str = "TORRPLAY_STORE_REPLACING_CHILD";

/// The torrents generation `generation` of the replacing child writes.
fn generation(generation: u32) -> Vec<StoredTorrent> {
    (0..16)
        .map(|n| {
            let n = generation * 100 + n;
            StoredTorrent {
                metainfo: Some(vec![(n % 251) as u8; 64 * 1024]),
                // Microseconds apart, since Windows keeps system times to
                // 100 ns and equal times would list by ID instead.
                ..torrent(n, u64::from(n) * 1000)
            }
        })
        .collect()
}

/// The writing child of the replacement recovery test: replaces every
/// torrent with the next generation's, reporting each, until killed.
#[test]
#[ignore = "run by the replacement recovery test as its writing child"]
fn replacing_child() {
    let Ok(path) = std::env::var(REPLACING_CHILD) else {
        return;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (store, _) = Store::open(Path::new(&path)).unwrap();
        let mut out = std::io::stdout();
        let mut n = 0;
        loop {
            n += 1;
            store
                .replace(Replacement {
                    torrents: generation(n),
                    settings: StoredSettings::default(),
                    profiles: Vec::new(),
                    progress: Vec::new(),
                    titles: Vec::new(),
                    temporary_progress: Vec::new(),
                    dismissals: Vec::new(),
                    images: Box::new(|_| Ok(Vec::new())),
                })
                .await
                .unwrap();
            writeln!(out, "inserted {n}").unwrap();
            out.flush().unwrap();
        }
    });
}

/// BAK-10: a process killed while it replaces the records leaves one
/// generation of them whole.
#[test]
fn replacements_killed_at_any_moment_leave_one_generation() {
    let dir = TempDir::new().unwrap();
    for (round, delay_ms) in [0u64, 1, 3, 7, 11, 17].into_iter().enumerate() {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "replacing_child", "--ignored", "--nocapture"])
            .env(REPLACING_CHILD, dir.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        wait_for_insert(&mut child);
        std::thread::sleep(Duration::from_millis(delay_ms));
        child.kill().unwrap();
        child.wait().unwrap();

        let (store, torrents) = open(&dir);
        drop(store);
        let first = torrents.first().expect("a generation was written");
        let n = u32::from_be_bytes(first.info_hash.as_bytes()[..4].try_into().unwrap());
        assert_eq!(
            torrents,
            generation(n / 100),
            "round {round}: one generation, whole"
        );
    }
}

#[tokio::test]
async fn expiry_invalidates_a_temporary_revision_during_a_refused_persisted_add() {
    let dir = TempDir::new().unwrap();
    let (store, _) = open(&dir);
    let owner = profile(1, "Alex");
    store.insert_profile(&owner).await.unwrap();
    let file = FileId::derive(&["Film.mkv"]);
    let at = |n| SystemTime::UNIX_EPOCH + Duration::from_secs(n);
    let key = |n| ProgressRevisionKey {
        profile: owner.id.clone(),
        file: file.clone(),
        info_hash: info_hash(1),
        torrent: id(n),
    };
    store
        .register_temporary_progress(info_hash(1))
        .await
        .unwrap();
    store
        .set_temporary_progress(&StoredTemporaryProgress {
            profile: owner.id.clone(),
            info_hash: info_hash(1),
            file: file.clone(),
            progress: Progress {
                position_ms: 1000,
                duration_ms: 10000,
                viewed_at: None,
                updated_at: at(1),
            },
        })
        .await
        .unwrap();
    let original = store.progress_revision(key(2)).await.unwrap();
    store.insert(torrent(1, 2)).await.unwrap();
    let persisted = store.progress_revision(key(1)).await.unwrap();
    store
        .expire_temporary_progress(at(2), at(3), Default::default())
        .await
        .unwrap();
    assert_eq!(store.progress_revision(key(1)).await.unwrap(), persisted);
    store.delete(&id(1)).await.unwrap();
    store
        .register_temporary_progress(info_hash(1))
        .await
        .unwrap();
    assert_ne!(store.progress_revision(key(3)).await.unwrap(), original);
    store.close().await.unwrap();
}
