// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::time::SystemTime;

use rusqlite::{Connection, OptionalExtension, params};
use torrplay_core::id::{FileId, InfoHashV1, ProfileId, TorrentId};

use crate::schema::to_ns;
use crate::{ProgressWritePermit, StoreError};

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

pub(crate) fn issue(
    connection: &Connection,
    profile: &ProfileId,
    info_hash: &InfoHashV1,
    file: &FileId,
    now: SystemTime,
    cutoff: SystemTime,
) -> Result<ProgressWritePermit, StoreError> {
    expire(connection, cutoff)?;
    let profile_id = profile.as_str();
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM profiles WHERE id = ?1)",
        [profile_id],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(StoreError::UnknownProfile);
    }
    Ok(connection.query_row(
        "INSERT INTO progress_write_permits VALUES (?1, ?2, ?3, lower(hex(randomblob(16))),
                                                     lower(hex(randomblob(16))), ?4)
         ON CONFLICT (profile_id, info_hash, file_id) DO UPDATE SET
             permit = excluded.permit, touched_at_ns = excluded.touched_at_ns
         RETURNING permit, revision",
        params![
            profile_id,
            info_hash.as_bytes().as_slice(),
            file.as_str(),
            to_ns(now)?
        ],
        |row| {
            Ok(ProgressWritePermit {
                permit: row.get(0)?,
                revision: row.get(1)?,
            })
        },
    )?)
}

/// Advance the revision in the same transaction as the progress mutation.
/// A mismatched permit leaves both the permit and the progress untouched.
pub(crate) fn advance(
    connection: &Connection,
    profile: &ProfileId,
    info_hash: &[u8],
    file: &FileId,
    permit: Option<&str>,
    touched_at: Option<SystemTime>,
) -> Result<bool, StoreError> {
    let updated = connection.execute(
        "UPDATE progress_write_permits SET
            revision = coalesce(?4, lower(hex(randomblob(16)))), permit = NULL,
            touched_at_ns = coalesce(?5, touched_at_ns)
         WHERE profile_id = ?1 AND info_hash = ?2 AND file_id = ?3
             AND (?4 IS NULL OR permit = ?4)",
        params![
            profile.as_str(),
            info_hash,
            file.as_str(),
            permit,
            touched_at.map(to_ns).transpose()?
        ],
    )?;
    Ok(permit.is_none() || updated == 1)
}

pub(crate) fn expire(connection: &Connection, cutoff: SystemTime) -> Result<(), StoreError> {
    connection.execute(
        "DELETE FROM progress_write_permits AS pending WHERE touched_at_ns < ?1
         AND NOT EXISTS (SELECT 1 FROM torrents WHERE info_hash = pending.info_hash)
         AND NOT EXISTS (SELECT 1 FROM temporary_progress AS saved
           WHERE saved.profile_id = pending.profile_id AND saved.info_hash = pending.info_hash
             AND saved.file_id = pending.file_id)",
        [to_ns(cutoff)?],
    )?;
    Ok(())
}
