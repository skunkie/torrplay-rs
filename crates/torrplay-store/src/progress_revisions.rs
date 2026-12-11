// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::collections::HashSet;
use std::time::SystemTime;

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use torrplay_core::id::{FileId, InfoHashV1, ProfileId, TorrentId};

use crate::schema::to_ns;
use crate::{ProgressRevisionKey, StoreError};

pub(crate) fn info_hash(
    connection: &Connection,
    torrent: &TorrentId,
) -> Result<Vec<u8>, StoreError> {
    connection
        .query_row(
            "SELECT info_hash FROM torrents WHERE id = ?1",
            [torrent.as_str()],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(StoreError::UnknownTorrent)
}

pub(crate) fn register_temporary(
    connection: &Connection,
    hash: InfoHashV1,
) -> Result<(), StoreError> {
    connection.execute(
        "INSERT INTO torrent_progress_epochs (info_hash, epoch) VALUES (?1, randomblob(16))
         ON CONFLICT (info_hash) DO UPDATE SET absent_since_ns = NULL
         WHERE absent_since_ns IS NOT NULL",
        [hash.as_bytes().as_slice()],
    )?;
    Ok(())
}

fn scope(connection: &Connection, key: &ProgressRevisionKey) -> Result<String, StoreError> {
    let (epoch, profile_exists, torrent_epoch): ([u8; 16], bool, Option<[u8; 16]>) = connection
        .query_row(
            "SELECT epoch, EXISTS (SELECT 1 FROM profiles WHERE id = ?1),
                (SELECT epoch FROM torrent_progress_epochs
                 WHERE info_hash = ?2 AND (torrent_id IS NULL OR torrent_id = ?3))
             FROM progress_revision_epoch WHERE id = 1",
            params![
                key.profile.as_str(),
                key.info_hash.as_bytes().as_slice(),
                key.torrent.as_str()
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
    if !profile_exists {
        return Err(StoreError::UnknownProfile);
    }
    // A temporary torrent keeps its epoch across re-adds and promotion.
    // A fresh persisted registration uses its public ID instead.
    let registration = torrent_epoch
        .as_ref()
        .map_or(key.torrent.as_str().as_bytes(), |epoch| epoch.as_slice());
    let digest = Sha256::new()
        .chain_update(epoch)
        .chain_update(registration)
        .chain_update(key.profile.as_str())
        .chain_update(key.file.as_str())
        .finalize();
    let revision = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(revision)
}

pub(crate) fn revision(
    connection: &Connection,
    key: &ProgressRevisionKey,
) -> Result<String, StoreError> {
    let current = connection
        .query_row(
            "SELECT revision FROM progress_revisions
         WHERE profile_id = ?1 AND info_hash = ?2 AND file_id = ?3",
            params![
                key.profile.as_str(),
                key.info_hash.as_bytes().as_slice(),
                key.file.as_str()
            ],
            |row| row.get(0),
        )
        .optional()?;
    match current {
        Some(revision) => Ok(revision),
        None => scope(connection, key),
    }
}

/// Advance the revision in the same transaction as the progress mutation.
pub(crate) fn advance(
    connection: &Connection,
    profile: &ProfileId,
    info_hash: &[u8],
    file: &FileId,
    changed_at: SystemTime,
) -> Result<(), StoreError> {
    write_revision(connection, profile, info_hash, file, changed_at, None)
}

pub(crate) fn write_revision(
    connection: &Connection,
    profile: &ProfileId,
    info_hash: &[u8],
    file: &FileId,
    changed_at: SystemTime,
    revision: Option<&str>,
) -> Result<(), StoreError> {
    connection.execute(
        "INSERT INTO progress_revisions
             (profile_id, info_hash, file_id, revision, touched_at_ns, temporary)
         SELECT ?1, ?2, ?3, coalesce(?5, lower(hex(randomblob(16)))), ?4,
             NOT EXISTS (SELECT 1 FROM torrents WHERE info_hash = ?2)
         WHERE EXISTS (SELECT 1 FROM profiles WHERE id = ?1)
         ON CONFLICT (profile_id, info_hash, file_id) DO UPDATE SET
             revision = excluded.revision, touched_at_ns = excluded.touched_at_ns",
        params![
            profile.as_str(),
            info_hash,
            file.as_str(),
            to_ns(changed_at)?,
            revision
        ],
    )?;
    Ok(())
}

// Limit selected epochs and standalone revisions per sweep, not rows scanned
// or deleted. Expiring an epoch removes all its eligible revisions atomically.
// A null absence time sorts before every valid cutoff, including the Unix epoch.
const PRUNE_BATCH: usize = 256;
const ABSENT_EPOCHS: &str = "SELECT info_hash, absent_since_ns IS NULL
    FROM torrent_progress_epochs
    WHERE torrent_id IS NULL AND ifnull(absent_since_ns, -1) < ?1";

/// Revisions for absent temporary torrents without saved progress.
const PRUNABLE_REVISIONS: &str = "SELECT pending.info_hash, pending.rowid
    FROM progress_revisions AS pending
    WHERE temporary = 1 AND touched_at_ns < ?1
      AND NOT EXISTS (SELECT 1 FROM torrent_progress_epochs AS epoch
        WHERE epoch.info_hash = pending.info_hash AND epoch.torrent_id IS NULL)
      AND NOT EXISTS (SELECT 1 FROM temporary_progress AS saved
        WHERE saved.profile_id = pending.profile_id AND saved.info_hash = pending.info_hash
          AND saved.file_id = pending.file_id)";

fn candidates<T: rusqlite::types::FromSql>(
    connection: &Connection,
    query: &str,
    cutoff: i64,
    active: &HashSet<InfoHashV1>,
    limit: usize,
) -> Result<Vec<(InfoHashV1, T)>, StoreError> {
    let mut statement = connection.prepare_cached(query)?;
    let mut rows = statement.query([cutoff])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let hash = InfoHashV1::from_bytes(row.get(0)?);
        if !active.contains(&hash) {
            result.push((hash, row.get(1)?));
            if result.len() == limit {
                break;
            }
        }
    }
    Ok(result)
}

pub(crate) fn has_prunable(
    connection: &Connection,
    cutoff: SystemTime,
    active: &HashSet<InfoHashV1>,
) -> Result<bool, StoreError> {
    let cutoff = to_ns(cutoff)?;
    for query in [ABSENT_EPOCHS, PRUNABLE_REVISIONS] {
        if !candidates::<i64>(connection, query, cutoff, active, 1)?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn prune(
    connection: &Connection,
    cutoff: SystemTime,
    now: SystemTime,
    active: &HashSet<InfoHashV1>,
) -> Result<(), StoreError> {
    let cutoff = to_ns(cutoff)?;
    let now = to_ns(now)?;
    for (hash, newly_absent) in
        candidates::<bool>(connection, ABSENT_EPOCHS, cutoff, active, PRUNE_BATCH)?
    {
        if newly_absent {
            // Start retention when we observe the torrent gone, including
            // after a restart that removed a previously active torrent.
            connection.execute(
                "UPDATE torrent_progress_epochs SET absent_since_ns = ?2 WHERE info_hash = ?1",
                params![hash.as_bytes().as_slice(), now],
            )?;
        } else {
            // Expire the hash atomically. Re-adding it between sweeps must
            // never attach a fresh epoch to a leftover expired revision.
            connection.execute(
                "DELETE FROM progress_revisions AS pending
                 WHERE temporary = 1 AND info_hash = ?1 AND touched_at_ns < ?2
                   AND NOT EXISTS (SELECT 1 FROM temporary_progress AS saved
                     WHERE saved.profile_id = pending.profile_id AND saved.info_hash = pending.info_hash
                       AND saved.file_id = pending.file_id)",
                params![hash.as_bytes().as_slice(), cutoff],
            )?;
            connection.execute(
                "DELETE FROM torrent_progress_epochs WHERE info_hash = ?1",
                [hash.as_bytes().as_slice()],
            )?;
        }
    }
    // Never prune a file revision while its original epoch can still be
    // used. Falling back to it could revive a completion that was superseded.
    let expired = candidates::<i64>(connection, PRUNABLE_REVISIONS, cutoff, active, PRUNE_BATCH)?;
    let mut delete =
        connection.prepare_cached("DELETE FROM progress_revisions WHERE rowid = ?1")?;
    for (_, rowid) in expired {
        delete.execute([rowid])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn readding_a_torrent_between_sweeps_cannot_revive_expired_file_revisions() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("schema.sql")).unwrap();
        db.execute(
            "INSERT INTO profiles (id, name, created_at_ns) VALUES ('p', 'Alex', 0)",
            [],
        )
        .unwrap();
        let hash = InfoHashV1::from_bytes([1; 20]);
        register_temporary(&db, hash).unwrap();
        for file in 0..=PRUNE_BATCH {
            db.execute(
                "INSERT INTO progress_revisions VALUES ('p', ?1, ?2, 'stale', 0, 1)",
                params![hash.as_bytes().as_slice(), file.to_string()],
            )
            .unwrap();
        }
        let at = |n| SystemTime::UNIX_EPOCH + Duration::from_secs(n);
        prune(&db, at(0), at(1), &HashSet::new()).unwrap();
        prune(&db, at(2), at(3), &HashSet::new()).unwrap();
        register_temporary(&db, hash).unwrap();
        let remaining: i64 = db
            .query_row("SELECT count(*) FROM progress_revisions", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(remaining, 0);
    }

    #[test]
    fn large_expiry_backlogs_drain_in_batches_and_keep_active_epochs() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("schema.sql")).unwrap();
        for n in 0..PRUNE_BATCH + 2 {
            let mut hash = [0; 20];
            hash[..8].copy_from_slice(&(n as u64).to_le_bytes());
            register_temporary(&db, InfoHashV1::from_bytes(hash)).unwrap();
        }
        let active = HashSet::from([InfoHashV1::from_bytes([0; 20])]);
        let at = |n| SystemTime::UNIX_EPOCH + Duration::from_secs(n);
        let count = || {
            db.query_row("SELECT count(*) FROM torrent_progress_epochs", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        };
        for _ in 0..2 {
            prune(&db, at(0), at(1), &active).unwrap();
        }
        prune(&db, at(2), at(3), &active).unwrap();
        assert_eq!(count(), 2);
        assert!(has_prunable(&db, at(2), &active).unwrap());
        prune(&db, at(2), at(3), &active).unwrap();
        assert_eq!(count(), 1);
        assert!(!has_prunable(&db, at(2), &active).unwrap());
        assert!(has_prunable(&db, at(2), &HashSet::new()).unwrap());
    }
}
