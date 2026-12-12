// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::collections::HashSet;
use std::time::SystemTime;

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use torrplay_core::id::{FileId, InfoHashV1, ProfileId, TorrentId};

use crate::schema::to_ns;
use crate::{ProgressReceipt, ProgressRevisionKey, ProgressSave, ProgressSaveResult, StoreError};
use crate::{StoredProgress, StoredTemporaryProgress, profiles};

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

fn stored_receipt(
    connection: &Connection,
    profile: &ProfileId,
    scope: &str,
    id: &str,
) -> Result<Option<(Vec<u8>, ProgressReceipt)>, StoreError> {
    Ok(connection
        .query_row(
            "SELECT input, outcome, applied FROM progress_save_receipts
         WHERE profile_id = ?1 AND scope = ?2 AND save_id = ?3",
            params![profile.as_str(), scope, id],
            |row| {
                Ok((
                    row.get(0)?,
                    ProgressReceipt {
                        body: row.get(1)?,
                        applied: row.get(2)?,
                    },
                ))
            },
        )
        .optional()?)
}

pub(crate) fn receipt(
    connection: &Connection,
    key: &ProgressRevisionKey,
    id: &str,
) -> Result<Option<ProgressReceipt>, StoreError> {
    let scope = scope(connection, key)?;
    Ok(stored_receipt(connection, &key.profile, &scope, id)?.map(|(_, receipt)| receipt))
}

pub(crate) fn save(
    connection: &Connection,
    key: &ProgressRevisionKey,
    save: ProgressSave,
) -> Result<ProgressSaveResult, StoreError> {
    let scope = scope(connection, key)?;
    if let Some((input, receipt)) = stored_receipt(connection, &key.profile, &scope, &save.id)? {
        return Ok(if input == save.input {
            ProgressSaveResult::Repeated(receipt)
        } else {
            ProgressSaveResult::ReusedId
        });
    }
    if save.issued_in_future {
        return Ok(ProgressSaveResult::FromFuture);
    }
    let pruned: i64 = connection.query_row(
        "SELECT pruned_through_ms FROM progress_save_clock WHERE id = 1",
        [],
        |row| row.get(0),
    )?;
    if save.expires_at_ms <= save.now_ms.max(pruned) {
        return Ok(ProgressSaveResult::Expired);
    }
    prune_receipts(connection, save.now_ms)?;
    // Keep the on-disk limit independent of the number of profiles and files.
    let full = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM progress_save_receipts LIMIT 1 OFFSET 99999)",
        [],
        |row| row.get::<_, bool>(0),
    )?;
    if full {
        return Ok(ProgressSaveResult::Capacity);
    }
    let applied = revision(connection, key)? == save.expected_revision;
    let body = if applied {
        if save.temporary {
            profiles::set_temporary_progress(
                connection,
                &StoredTemporaryProgress {
                    profile: key.profile.clone(),
                    info_hash: key.info_hash,
                    file: key.file.clone(),
                    progress: save.progress,
                },
            )?;
        } else {
            profiles::set_progress(
                connection,
                &StoredProgress {
                    profile: key.profile.clone(),
                    torrent: key.torrent.clone(),
                    file: key.file.clone(),
                    progress: save.progress,
                },
            )?;
        }
        write_revision(
            connection,
            &key.profile,
            key.info_hash.as_bytes(),
            &key.file,
            save.progress.updated_at,
            Some(&save.new_revision),
        )?;
        save.applied_body
    } else {
        save.stale_body
    };
    connection.execute(
        "INSERT INTO progress_save_receipts
             (profile_id, scope, info_hash, save_id, input, outcome, applied, expires_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            key.profile.as_str(),
            scope,
            key.info_hash.as_bytes().as_slice(),
            save.id,
            save.input,
            body,
            applied,
            save.expires_at_ms
        ],
    )?;
    Ok(ProgressSaveResult::Recorded(ProgressReceipt {
        body,
        applied,
    }))
}

fn prune_receipts(connection: &Connection, now_ms: i64) -> Result<(), StoreError> {
    let latest_expiry: Option<i64> = connection.query_row(
        "SELECT max(expires_at_ms) FROM progress_save_receipts WHERE expires_at_ms <= ?1",
        [now_ms],
        |row| row.get(0),
    )?;
    if let Some(expiry) = latest_expiry {
        connection.execute(
            "DELETE FROM progress_save_receipts WHERE expires_at_ms <= ?1",
            [expiry],
        )?;
        connection.execute(
            "UPDATE progress_save_clock SET pruned_through_ms = max(pruned_through_ms, ?1) WHERE id = 1",
            [expiry],
        )?;
    }
    Ok(())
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

fn write_revision(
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

/// Revisions for absent temporary torrents without saved progress.
const PRUNABLE_HASHES: &str = "SELECT DISTINCT pending.info_hash
    FROM progress_revisions AS pending
    WHERE temporary = 1 AND touched_at_ns < ?1
      AND NOT EXISTS (SELECT 1 FROM torrent_progress_epochs AS epoch
        WHERE epoch.info_hash = pending.info_hash AND epoch.torrent_id IS NULL)
      AND NOT EXISTS (SELECT 1 FROM temporary_progress AS saved
        WHERE saved.profile_id = pending.profile_id AND saved.info_hash = pending.info_hash
          AND saved.file_id = pending.file_id)";

fn absent_epochs(
    connection: &Connection,
    cutoff: i64,
    active: &HashSet<InfoHashV1>,
) -> Result<Vec<(InfoHashV1, bool)>, StoreError> {
    let mut query = connection.prepare_cached(
        "SELECT info_hash, absent_since_ns IS NULL FROM torrent_progress_epochs
         WHERE torrent_id IS NULL AND (absent_since_ns IS NULL OR absent_since_ns < ?1)
           AND NOT EXISTS (SELECT 1 FROM progress_save_receipts AS receipt
                           WHERE receipt.info_hash = torrent_progress_epochs.info_hash)",
    )?;
    let mut rows = query.query([cutoff])?;
    let mut absent = Vec::new();
    while let Some(row) = rows.next()? {
        let hash = InfoHashV1::from_bytes(row.get(0)?);
        if !active.contains(&hash) {
            absent.push((hash, row.get(1)?));
        }
    }
    Ok(absent)
}

pub(crate) fn has_prunable(
    connection: &Connection,
    cutoff: SystemTime,
    now: SystemTime,
    active: &HashSet<InfoHashV1>,
) -> Result<bool, StoreError> {
    let expired = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM progress_save_receipts WHERE expires_at_ms <= ?1)",
        [to_ns(now)? / 1_000_000],
        |row| row.get::<_, bool>(0),
    )?;
    if expired {
        return Ok(true);
    }
    let cutoff = to_ns(cutoff)?;
    if !absent_epochs(connection, cutoff, active)?.is_empty() {
        return Ok(true);
    }
    let mut query = connection.prepare_cached(PRUNABLE_HASHES)?;
    let hashes = query.query_map([cutoff], |row| row.get::<_, [u8; 20]>(0))?;
    for hash in hashes {
        if !active.contains(&InfoHashV1::from_bytes(hash?)) {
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
    prune_receipts(connection, now / 1_000_000)?;
    for (hash, newly_absent) in absent_epochs(connection, cutoff, active)? {
        if newly_absent {
            // Start retention when we observe the torrent gone, including
            // after a restart that removed a previously active torrent.
            connection.execute(
                "UPDATE torrent_progress_epochs SET absent_since_ns = ?2 WHERE info_hash = ?1",
                params![hash.as_bytes().as_slice(), now],
            )?;
        } else {
            connection.execute(
                "DELETE FROM torrent_progress_epochs WHERE info_hash = ?1",
                [hash.as_bytes().as_slice()],
            )?;
        }
    }
    // Never prune a file revision while its original epoch can still be
    // used. Falling back to it could revive a completion that was superseded.
    let mut expired = connection.prepare_cached(PRUNABLE_HASHES)?;
    let hashes = expired
        .query_map([cutoff], |row| row.get::<_, [u8; 20]>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut delete = connection.prepare_cached(
        "DELETE FROM progress_revisions AS pending
         WHERE temporary = 1 AND info_hash = ?1 AND touched_at_ns < ?2
           AND NOT EXISTS (SELECT 1 FROM temporary_progress AS saved
             WHERE saved.profile_id = pending.profile_id AND saved.info_hash = pending.info_hash
               AND saved.file_id = pending.file_id)",
    )?;
    for hash in hashes {
        if !active.contains(&InfoHashV1::from_bytes(hash)) {
            delete.execute(params![hash.as_slice(), cutoff])?;
        }
    }
    Ok(())
}
