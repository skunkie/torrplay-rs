// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Whole copies of the records, for backups: a snapshot of the database
//! that is read while the store goes on, and the replacement of every
//! record a restore writes in one transaction.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use torrplay_core::id::{ProfileId, TorrentId};
use torrplay_core::profiles::Profile;

use crate::images::{self, Images};
use crate::{
    StoreError, StoredDismissal, StoredProgress, StoredSettings, StoredTemporaryProgress,
    StoredTitleProgress, StoredTorrent, profiles, progress_revisions, schema, worker,
};

/// The owner of a poster or an avatar a [`Replacement`] describes.
#[derive(Clone, Copy, Debug)]
pub enum ImageOwner<'a> {
    /// A torrent's poster.
    Torrent(&'a TorrentId),
    /// A profile's avatar.
    Profile(&'a ProfileId),
}

/// Reads the bytes of each image a [`Replacement`] describes.
pub type ImageReader = Box<dyn FnMut(ImageOwner<'_>) -> std::io::Result<Vec<u8>> + Send>;

/// Every torrent, profile, and setting a restore writes in place of the
/// stored ones.
pub struct Replacement {
    /// The torrents, with their torrent files; their posters' descriptions
    /// name images that [`images`](Self::images) reads.
    pub torrents: Vec<StoredTorrent>,
    /// The explicit settings.
    pub settings: StoredSettings,
    /// The profiles; their avatars' descriptions name images as posters do.
    pub profiles: Vec<Profile>,
    /// File progress, of the torrents and profiles above.
    pub progress: Vec<StoredProgress>,
    /// Title progress.
    pub titles: Vec<StoredTitleProgress>,
    /// Temporary torrents' progress.
    pub temporary_progress: Vec<StoredTemporaryProgress>,
    /// Up next dismissals, of the torrents and profiles above.
    pub dismissals: Vec<StoredDismissal>,
    /// Reads each image while the transaction runs, one at a time, so they
    /// need not all be in memory.
    pub images: ImageReader,
}

/// What a [`Snapshot`] holds: the records [`Store::open`](crate::Store::open)
/// returns, without the credentials.
#[derive(Debug)]
pub struct SnapshotContents {
    /// Torrents in creation order. [`Snapshot::open`] includes torrent files.
    /// With [`Snapshot::for_export`], read them on demand via [`Snapshot::metainfo`].
    pub torrents: Vec<StoredTorrent>,
    /// The explicit settings.
    pub settings: StoredSettings,
    /// The profiles.
    pub profiles: Vec<Profile>,
    /// File progress.
    pub progress: Vec<StoredProgress>,
    /// Title progress.
    pub titles: Vec<StoredTitleProgress>,
    /// Temporary torrents' progress.
    pub temporary_progress: Vec<StoredTemporaryProgress>,
    /// Up next dismissals.
    pub dismissals: Vec<StoredDismissal>,
}

/// A copy of the database that [`Store::snapshot`](crate::Store::snapshot)
/// wrote, read without the store.
pub struct Snapshot {
    connection: Connection,
}

/// Size of live SQLite pages and the rows expanded by backup generation.
#[derive(Clone, Copy)]
pub struct BackupUsage {
    pub live_bytes: i64,
    pub torrents: i64,
    pub rows: i64,
    pub blobs: i64,
    pub largest_metainfo: i64,
}

impl BackupUsage {
    pub(crate) fn read(db: &Connection) -> Result<Self, StoreError> {
        // Use the logical page map. A WAL can contain many versions of
        // one page and the main file keeps reusable pages after deletion.
        Ok(db.query_row(
            "SELECT (page_count - freelist_count)*page_size,
            (SELECT count(*) FROM torrents),
            (SELECT count(*) FROM profiles)+(SELECT count(*) FROM progress)
            +(SELECT count(*) FROM title_progress)+(SELECT count(*) FROM temporary_progress)
            +(SELECT count(*) FROM up_next_dismissals)+(SELECT count(*) FROM torrent_categories)
            +(SELECT count(*) FROM torrent_genres),
            (SELECT count(*) FROM torrent_metainfo)+(SELECT count(*) FROM torrent_posters)
            +(SELECT count(*) FROM profile_avatars),
            coalesce((SELECT max(length(bytes)) FROM torrent_metainfo),0)
            FROM pragma_page_count, pragma_freelist_count, pragma_page_size",
            [],
            |row| {
                Ok(Self {
                    live_bytes: row.get(0)?,
                    torrents: row.get(1)?,
                    rows: row.get(2)?,
                    blobs: row.get(3)?,
                    largest_metainfo: row.get(4)?,
                })
            },
        )?)
    }
}

impl Snapshot {
    /// Replay a restore on the disposable export snapshot. A compact copy
    /// can use fewer pages than inserting the same rows with new versions.
    pub fn replacement_usage(
        path: &Path,
        replacement: Replacement,
    ) -> Result<BackupUsage, StoreError> {
        let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.pragma_update(None, "foreign_keys", true)?;
        let transaction = db.transaction()?;
        replace(&transaction, replacement)?;
        let usage = BackupUsage::read(&transaction)?;
        transaction.rollback()?;
        Ok(usage)
    }

    /// Measure the immutable copy before allocating record collections.
    pub fn usage(path: &Path) -> Result<BackupUsage, StoreError> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        BackupUsage::read(&db)
    }

    /// Opens the copy at `path` read-only, with its records. Blocks on disk
    /// I/O.
    pub fn open(path: &Path) -> Result<(Self, SnapshotContents), StoreError> {
        Self::read(path, true)
    }

    /// Leave metadata blobs on disk for the ZIP writer.
    pub fn for_export(path: &Path) -> Result<(Self, SnapshotContents), StoreError> {
        Self::read(path, false)
    }

    /// Load only the current ZIP member.
    pub fn metainfo(&self, id: &TorrentId) -> Result<Option<Vec<u8>>, StoreError> {
        use rusqlite::OptionalExtension;
        Ok(self
            .connection
            .query_row(
                "SELECT bytes FROM torrent_metainfo WHERE torrent_id=?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .optional()?)
    }

    fn read(path: &Path, blobs: bool) -> Result<(Self, SnapshotContents), StoreError> {
        let mut connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let contents = SnapshotContents {
            torrents: schema::torrent_records(&mut connection, blobs)?,
            settings: schema::settings(&connection)?,
            profiles: profiles::profiles(&connection)?,
            progress: profiles::progress(&connection)?,
            titles: profiles::titles(&connection)?,
            temporary_progress: profiles::temporary_progress(&connection)?,
            dismissals: profiles::dismissals(&connection)?,
        };
        Ok((Self { connection }, contents))
    }

    /// The bytes of torrent `id`'s poster, if it has one.
    pub fn poster(&self, id: &TorrentId) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(images::one(&self.connection, Images::Posters, id.as_str())?.map(|(_, bytes)| bytes))
    }

    /// The bytes of profile `id`'s avatar, if it has one.
    pub fn avatar(&self, id: &ProfileId) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(images::one(&self.connection, Images::Avatars, id.as_str())?.map(|(_, bytes)| bytes))
    }
}

/// Deletes every torrent and profile, with all that refers to them, and
/// writes `replacement` instead. The credentials, the media server's UDN,
/// and the record of runs stay.
pub(crate) fn replace(
    connection: &Connection,
    mut replacement: Replacement,
) -> Result<(), StoreError> {
    // Torrent files, labels, posters, avatars, progress, and dismissals go
    // with their torrents and profiles.
    connection.execute_batch(
        "DELETE FROM torrents; DELETE FROM profiles; DELETE FROM torrent_progress_epochs;",
    )?;
    connection.execute(
        "UPDATE progress_revision_epoch SET epoch = randomblob(16)",
        [],
    )?;
    schema::set_settings(connection, &replacement.settings)?;
    for torrent in &replacement.torrents {
        worker::insert(connection, torrent)?;
        if let Some(poster) = &torrent.poster {
            let bytes = (replacement.images)(ImageOwner::Torrent(&torrent.id))
                .map_err(StoreError::Image)?;
            images::set(
                connection,
                Images::Posters,
                torrent.id.as_str(),
                poster,
                &bytes,
            )?;
        }
    }
    for profile in &replacement.profiles {
        profiles::insert_profile(connection, profile)?;
        if let Some(avatar) = &profile.avatar {
            let bytes = (replacement.images)(ImageOwner::Profile(&profile.id))
                .map_err(StoreError::Image)?;
            images::set(
                connection,
                Images::Avatars,
                profile.id.as_str(),
                avatar,
                &bytes,
            )?;
        }
    }
    for progress in &replacement.progress {
        profiles::set_progress(connection, progress)?;
        let hash = progress_revisions::info_hash(connection, &progress.torrent)?;
        progress_revisions::write_revision(
            connection,
            &progress.profile,
            &hash,
            &progress.file,
            progress.progress.updated_at,
            torrplay_core::lifecycle::Retention::Persisted,
            None,
        )?;
    }
    for title in &replacement.titles {
        profiles::set_title_progress(connection, title)?;
    }
    for progress in &replacement.temporary_progress {
        profiles::set_temporary_progress(connection, progress)?;
        progress_revisions::write_revision(
            connection,
            &progress.profile,
            progress.info_hash.as_bytes(),
            &progress.file,
            progress.progress.updated_at,
            torrplay_core::lifecycle::Retention::Temporary,
            None,
        )?;
    }
    for dismissal in &replacement.dismissals {
        profiles::set_dismissal(connection, dismissal)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn replacement_limit_rolls_back_before_commit() -> Result<(), StoreError> {
        let directory = tempfile::tempdir().unwrap();
        let (store, original) = crate::Store::open(directory.path())?;
        let replacement = Replacement {
            torrents: vec![],
            settings: StoredSettings {
                version: original.settings.version + 1,
                ..Default::default()
            },
            profiles: vec![],
            progress: vec![],
            titles: vec![],
            temporary_progress: vec![],
            dismissals: vec![],
            images: Box::new(|_| unreachable!()),
        };
        let result = store
            .replace_checked(
                replacement,
                Some(Box::new(|stage, usage| {
                    if stage == crate::ReplacementStage::Current {
                        return Ok(());
                    }
                    assert!(usage.live_bytes > 0);
                    Err(StoreError::BackupCapacity {
                        reason: "database",
                        limit: 1,
                        observed: 2,
                    })
                })),
            )
            .await;
        store.close().await?;
        assert!(matches!(
            result,
            Err(StoreError::BackupCapacity {
                reason: "database",
                limit: 1,
                observed: 2
            })
        ));
        let (store, reopened) = crate::Store::open(directory.path())?;
        store.close().await?;
        assert_eq!(original.settings, reopened.settings);
        Ok(())
    }

    #[test]
    fn deleted_pages_no_longer_count_against_backup_capacity() -> Result<(), StoreError> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(include_str!("schema.sql"))?;
        db.execute_batch(
            "CREATE TABLE scratch(data BLOB); INSERT INTO scratch VALUES(zeroblob(9437184));",
        )?;
        let full = BackupUsage::read(&db)?.live_bytes;
        db.execute_batch("DELETE FROM scratch;")?;
        assert!(BackupUsage::read(&db)?.live_bytes + (8 << 20) < full);
        Ok(())
    }
}
