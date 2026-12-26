// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! The worker thread that owns the database connection and applies each
//! command in its own transaction.

#[cfg(feature = "test-support")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "test-support")]
use std::sync::{Arc, Mutex, PoisonError};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use tokio::sync::mpsc;
#[cfg(feature = "test-support")]
use tokio::sync::oneshot;
use torrplay_core::id::TorrentId;
use torrplay_core::library::Library;
use torrplay_core::lifecycle::{Configuration, Retention, StorageMode};

#[cfg(feature = "test-support")]
use crate::WritePause;
use crate::images::{self, Images};
use crate::schema::{self, to_ns, version};
use crate::{BackupUsage, Command, StoreError, StoredTorrent};
use crate::{backup, credentials, profiles, progress_revisions};

pub(crate) struct Worker {
    pub(crate) connection: Connection,
    #[cfg(feature = "test-support")]
    pub(crate) failing: Arc<AtomicBool>,
    #[cfg(feature = "test-support")]
    pub(crate) failing_reads: Arc<AtomicBool>,
    #[cfg(feature = "test-support")]
    pub(crate) write_pause: Arc<Mutex<Option<WritePause>>>,
}

impl Worker {
    /// Applies commands until every sender is gone, then checkpoints the
    /// write-ahead log into the database file.
    pub(crate) fn run(mut self, mut commands: mpsc::Receiver<Command>) -> Result<(), StoreError> {
        while let Some(command) = commands.blocking_recv() {
            // A caller that stopped waiting no longer needs the result.
            match command {
                Command::Insert(torrent, reply) => {
                    let _ = reply.send(self.write(|connection| insert(connection, &torrent)));
                }
                Command::RegisterTemporaryProgress(hash, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        progress_revisions::register_temporary(connection, hash)
                    }));
                }
                Command::Promote(torrent, poster, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        insert(connection, &torrent)?;
                        connection.execute(
                            "UPDATE progress_revisions SET temporary = 0
                             WHERE temporary = 1 AND info_hash = ?1",
                            [torrent.info_hash.as_bytes().as_slice()],
                        )?;
                        connection.execute(
                            "UPDATE torrent_progress_epochs SET torrent_id = ?1, absent_since_ns = NULL
                             WHERE info_hash = ?2",
                            params![torrent.id.as_str(), torrent.info_hash.as_bytes().as_slice()],
                        )?;
                        if let Some((image, bytes)) = poster {
                            images::set(
                                connection,
                                Images::Posters,
                                torrent.id.as_str(),
                                &image,
                                &bytes,
                            )?;
                        }
                        profiles::adopt_temporary_progress(
                            connection,
                            &torrent.info_hash,
                            &torrent.id,
                        )
                    }));
                }
                Command::SetConfiguration(id, configuration, applied, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        set_configuration(connection, &id, &configuration, applied)
                    }));
                }
                Command::SetStorageMode(id, storage_mode, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        let updated = connection.execute(
                            "UPDATE torrents SET storage_mode = ?2 WHERE id = ?1",
                            params![id.as_str(), storage_mode.as_str()],
                        )?;
                        if updated == 0 {
                            return Err(StoreError::UnknownTorrent);
                        }
                        Ok(())
                    }));
                }
                Command::RecordCleanShutdown(reply) => {
                    let _ = reply.send(self.write(|connection| {
                        connection
                            .execute("UPDATE runs SET clean_shutdown = 1 WHERE id = 1", [])?;
                        Ok(())
                    }));
                }
                Command::SetSettings(settings, approved, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        schema::set_settings(connection, &settings)?;
                        approved().then_some(()).ok_or(StoreError::SettingsCanceled)
                    }));
                }
                Command::SetMetainfo(id, bytes, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        require(connection, &id)?;
                        connection.execute(
                            "INSERT INTO torrent_metainfo (torrent_id, bytes) VALUES (?1, ?2)
                             ON CONFLICT (torrent_id) DO NOTHING",
                            params![id.as_str(), bytes],
                        )?;
                        Ok(())
                    }));
                }
                Command::SetPoster(id, poster, bytes, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        images::set(connection, Images::Posters, id.as_str(), &poster, &bytes)
                    }));
                }
                Command::DeletePoster(id, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        images::delete(connection, Images::Posters, id.as_str())
                    }));
                }
                Command::Poster(id, reply) => {
                    let _ =
                        reply.send(self.read(|connection| {
                            images::one(connection, Images::Posters, id.as_str())
                        }));
                }
                Command::Metainfo(id, reply) => {
                    let _ = reply.send(self.read(|connection| {
                        require(connection, &id)?;
                        Ok(connection
                            .query_row(
                                "SELECT bytes FROM torrent_metainfo WHERE torrent_id = ?1",
                                params![id.as_str()],
                                |row| row.get(0),
                            )
                            .optional()?)
                    }));
                }
                Command::InsertProfile(profile, reply) => {
                    let _ = reply.send(
                        self.write(|connection| profiles::insert_profile(connection, &profile)),
                    );
                }
                Command::RenameProfile(id, name, reply) => {
                    let _ = reply.send(
                        self.write(|connection| profiles::rename_profile(connection, &id, &name)),
                    );
                }
                Command::DeleteProfile(id, reply) => {
                    let _ = reply
                        .send(self.write(|connection| profiles::delete_profile(connection, &id)));
                }
                Command::SetAvatar(id, avatar, bytes, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        images::set(connection, Images::Avatars, id.as_str(), &avatar, &bytes)
                    }));
                }
                Command::DeleteAvatar(id, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        images::delete(connection, Images::Avatars, id.as_str())
                    }));
                }
                Command::Avatar(id, reply) => {
                    let _ =
                        reply.send(self.read(|connection| {
                            images::one(connection, Images::Avatars, id.as_str())
                        }));
                }
                Command::RetainedTemporaryRevision(key, reply) => {
                    let _ = reply.send(self.read(|connection| {
                        progress_revisions::retained_temporary_revision(connection, &key)
                    }));
                }
                Command::ProgressRevision(key, reply) => {
                    let _ = reply.send(
                        self.read(|connection| progress_revisions::revision(connection, &key)),
                    );
                }
                Command::SetProgress(progress, revision, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        let hash = progress_revisions::info_hash(connection, &progress.torrent)?;
                        progress_revisions::write_revision(
                            connection,
                            &progress.profile,
                            &hash,
                            &progress.file,
                            progress.progress.updated_at,
                            Retention::Persisted,
                            revision.as_deref(),
                        )?;
                        profiles::set_progress(connection, &progress)
                    }));
                }
                Command::DeleteProgress(profile, torrent, file, now, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        let hash = progress_revisions::info_hash(connection, &torrent)?;
                        profiles::delete_progress(connection, &profile, &torrent, &file)?;
                        progress_revisions::write_revision(
                            connection,
                            &profile,
                            &hash,
                            &file,
                            now,
                            Retention::Persisted,
                            None,
                        )?;
                        Ok(())
                    }));
                }
                Command::SetTitleProgress(progress, replaced, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        if let Some(replaced) = &replaced {
                            profiles::delete_title_progress(
                                connection,
                                &progress.profile,
                                replaced,
                            )?;
                        }
                        profiles::set_title_progress(connection, &progress)
                    }));
                }
                Command::SetTemporaryProgress(progress, revision, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        progress_revisions::write_revision(
                            connection,
                            &progress.profile,
                            progress.info_hash.as_bytes(),
                            &progress.file,
                            progress.progress.updated_at,
                            Retention::Temporary,
                            revision.as_deref(),
                        )?;
                        profiles::set_temporary_progress(connection, &progress)
                    }));
                }
                Command::DeleteTemporaryProgress(profile, info_hash, file, now, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        profiles::delete_temporary_progress(
                            connection, &profile, &info_hash, &file,
                        )?;
                        progress_revisions::write_revision(
                            connection,
                            &profile,
                            info_hash.as_bytes(),
                            &file,
                            now,
                            Retention::Temporary,
                            None,
                        )?;
                        Ok(())
                    }));
                }
                Command::HasPrunableProgressRevisions(cutoff, active, reply) => {
                    let _ = reply.send(self.read(|connection| {
                        progress_revisions::has_prunable(connection, cutoff, &active)
                    }));
                }
                Command::ExpireTemporaryProgress(cutoff, now, active, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        profiles::expire_temporary_progress(connection, cutoff)?;
                        progress_revisions::prune(connection, cutoff, now, &active)
                    }));
                }
                Command::DeleteTitleProgress(profile, key, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        profiles::delete_title_progress(connection, &profile, &key)
                    }));
                }
                Command::SetDismissal(dismissal, reply) => {
                    let _ = reply.send(
                        self.write(|connection| profiles::set_dismissal(connection, &dismissal)),
                    );
                }
                Command::SetPassword(hash, at, revoke, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        credentials::set_password(connection, &hash, at, revoke)
                    }));
                }
                Command::RemovePassword(key, reply) => {
                    let _ = reply.send(
                        self.write(|connection| credentials::remove_password(connection, &key)),
                    );
                }
                Command::InsertAccessToken(token, expired, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        credentials::insert_token(connection, &token, &expired)
                    }));
                }
                Command::DeleteAccessToken(id, reply) => {
                    #[cfg(feature = "test-support")]
                    self.pause_if_requested(true);
                    let _ = reply
                        .send(self.write(|connection| credentials::delete_token(connection, &id)));
                }
                Command::TouchAccessToken(id, at, reply) => {
                    let _ = reply.send(
                        self.write(|connection| credentials::touch_token(connection, &id, at)),
                    );
                }
                Command::Delete(id, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        connection.execute(
                            "DELETE FROM progress_revisions
                             WHERE temporary = 0 AND info_hash = (SELECT info_hash FROM torrents WHERE id = ?1)",
                            [id.as_str()],
                        )?;
                        // The torrent file, library lists, poster, progress,
                        // and dismissals go through the foreign keys.
                        connection.execute("DELETE FROM torrents WHERE id = ?1", [id.as_str()])?;
                        Ok(())
                    }));
                }
                Command::BackupUsage(reply) => {
                    let _ = reply.send(self.read(BackupUsage::read));
                }
                Command::Snapshot(path, reply) => {
                    reply(self.snapshot(&path));
                }
                Command::Replace(replacement, check, reply) => {
                    let _ = reply.send(self.write(|connection| {
                        if let Some(check) = &check {
                            check(
                                crate::ReplacementStage::Current,
                                backup::BackupUsage::read(connection)?,
                            )?;
                        }
                        backup::replace(connection, *replacement)?;
                        if let Some(check) = check {
                            check(
                                crate::ReplacementStage::Replacement,
                                backup::BackupUsage::read(connection)?,
                            )?;
                        }
                        Ok(())
                    }));
                }
            }
        }
        self.connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        Ok(())
    }

    #[cfg(feature = "test-support")]
    fn pause_if_requested(&self, deleting_token: bool) {
        let pause = self
            .write_pause
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take_if(|pause| pause.token_deletion_only == deleting_token);
        if let Some(pause) = pause {
            let (resume, released) = oneshot::channel();
            let _ = pause.entered.send(resume);
            let _ = released.blocking_recv();
        }
    }

    /// Runs `apply` in one immediate transaction, committed only if it
    /// succeeds.
    fn write<T>(
        &mut self,
        apply: impl FnOnce(&Connection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        #[cfg(feature = "test-support")]
        if self.failing.load(Ordering::SeqCst) {
            return Err(StoreError::Injected);
        }
        #[cfg(feature = "test-support")]
        self.pause_if_requested(false);
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = apply(&transaction)?;
        transaction.commit()?;
        Ok(result)
    }

    /// Copies the database to `path`. VACUUM INTO reads in its own
    /// transaction, so the copy is consistent, and cannot run inside one.
    fn snapshot(&mut self, path: &std::path::Path) -> Result<(), StoreError> {
        #[cfg(feature = "test-support")]
        if self.failing_reads.load(Ordering::SeqCst) {
            return Err(StoreError::Injected);
        }
        let text = path.to_str().ok_or_else(|| StoreError::DataDirectory {
            path: path.to_owned(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a UTF-8 path"),
        })?;
        self.connection.execute("VACUUM INTO ?1", [text])?;
        Ok(())
    }

    /// Runs `read` in one deferred transaction, which takes no write lock
    /// because it only reads.
    fn read<T>(
        &mut self,
        read: impl FnOnce(&Connection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        #[cfg(feature = "test-support")]
        if self.failing_reads.load(Ordering::SeqCst) {
            return Err(StoreError::Injected);
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        let value = read(&transaction)?;
        transaction.commit()?;
        Ok(value)
    }
}

/// Fails unless torrent `id` is stored.
fn require(connection: &Connection, id: &TorrentId) -> Result<(), StoreError> {
    let stored: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM torrents WHERE id = ?1)",
        [id.as_str()],
        |row| row.get(0),
    )?;
    if stored {
        Ok(())
    } else {
        Err(StoreError::UnknownTorrent)
    }
}

fn set_configuration(
    connection: &Connection,
    id: &TorrentId,
    configuration: &Configuration,
    applied: Option<StorageMode>,
) -> Result<(), StoreError> {
    let library = configuration.library();
    let updated = connection.execute(
        "UPDATE torrents
         SET desired_state = ?2, desired_storage_mode = ?3, configuration_version = ?4,
             title = ?5, kind = ?6, year = ?7, description = ?8, imdb_id = ?9,
             storage_mode = COALESCE(?10, storage_mode)
         WHERE id = ?1",
        params![
            id.as_str(),
            configuration.desired_state().as_str(),
            configuration.storage_mode().as_str(),
            version(configuration)?,
            library.title,
            library.kind.map(|kind| kind.as_str()),
            library.year,
            library.description,
            library.imdb_id,
            applied.map(|mode| mode.as_str()),
        ],
    )?;
    if updated == 0 {
        return Err(StoreError::UnknownTorrent);
    }
    set_labels(connection, id, library)
}

/// Replaces a torrent's categories and genres.
fn set_labels(
    connection: &Connection,
    id: &TorrentId,
    library: &Library,
) -> Result<(), StoreError> {
    for (table, labels) in [
        ("torrent_categories", &library.categories),
        ("torrent_genres", &library.genres),
    ] {
        connection.execute(
            &format!("DELETE FROM {table} WHERE torrent_id = ?1"),
            [id.as_str()],
        )?;
        let mut insert = connection.prepare_cached(&format!(
            "INSERT INTO {table} (torrent_id, position, name) VALUES (?1, ?2, ?3)"
        ))?;
        for (position, name) in (0i64..).zip(labels) {
            insert.execute(params![id.as_str(), position, name])?;
        }
    }
    Ok(())
}

pub(crate) fn insert(connection: &Connection, torrent: &StoredTorrent) -> Result<(), StoreError> {
    let library = torrent.configuration.library();
    connection.execute(
        "INSERT INTO torrents
             (id, info_hash, created_at_ns, desired_state, desired_storage_mode,
              configuration_version, storage_mode, magnet_uri, title, kind, year,
              description, imdb_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            torrent.id.as_str(),
            torrent.info_hash.as_bytes().as_slice(),
            to_ns(torrent.created_at)?,
            torrent.configuration.desired_state().as_str(),
            torrent.configuration.storage_mode().as_str(),
            version(&torrent.configuration)?,
            torrent.storage_mode.as_str(),
            torrent.magnet_uri,
            library.title,
            library.kind.map(|kind| kind.as_str()),
            library.year,
            library.description,
            library.imdb_id,
        ],
    )?;
    set_labels(connection, &torrent.id, library)?;
    if let Some(bytes) = &torrent.metainfo {
        connection.execute(
            "INSERT INTO torrent_metainfo (torrent_id, bytes) VALUES (?1, ?2)",
            params![torrent.id.as_str(), bytes],
        )?;
    }
    Ok(())
}
