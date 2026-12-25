// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! librqbit storage in files, for torrents in disk storage mode, as ADR 9
//! decides.
//!
//! Each disk torrent has a directory in the download directory, named by
//! its torrent ID. The [`paths`] module maps files from metadata and skips
//! padding files. The [resume bitfield](bitfield) sits beside the torrent's
//! directory and records pieces after their data is written and verified.
//! When TorrPlay supplies a resume bitfield at startup, librqbit hashes a
//! sample of the recorded pieces. An accepted bitfield skips a full check.
//!
//! When the torrent is deleted or moves to memory storage, TorrPlay closes
//! the files before attempting to delete the directory and bitfield.

pub mod bitfield;
mod io;
pub mod paths;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use anyhow::Context;
use librqbit::storage::{BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage};
use librqbit::{ManagedTorrentShared, TorrentMetadata};
use librqbit_core::hash_id::Id20;
use librqbit_core::lengths::ValidPieceIndex;
use torrplay_core::id::TorrentId;
use torrplay_core::metadata::ReportedMetadata;

use self::bitfield::ResumeBitfield;
use self::io::FileAt;
use crate::inspect;
use crate::storage::Layout;

/// Identifies download directory entries that TorrPlay treats as its data.
pub fn download_entry_torrent_id(name: &OsStr) -> Option<TorrentId> {
    let name = name.to_str()?;
    let stem = match name.rsplit_once('.') {
        Some((stem, bitfield::EXTENSION)) => stem,
        _ => name,
    };
    TorrentId::from_stored(stem)
}

/// Why a torrent cannot use disk storage where it would go.
#[derive(Debug, thiserror::Error)]
pub enum DiskRefusal {
    /// Its files cannot be laid out on disk.
    #[error(transparent)]
    Unmappable(#[from] paths::UnmappablePaths),
    /// The filesystem has too little free space for its files.
    #[error("the torrent's files need {needed_bytes} bytes, and {available_bytes} are free")]
    InsufficientStorage {
        /// The files' total size.
        needed_bytes: u64,
        /// The free space.
        available_bytes: u64,
    },
    /// The free space could not be read.
    #[error("the free space could not be read")]
    Io(#[from] std::io::Error),
}

/// Checks that a torrent with `metadata` can keep its files in `directory`:
/// that they map to file names, and, unless the directory already holds
/// data, that its filesystem has room for them.
pub fn check(directory: &Path, metadata: &ReportedMetadata) -> Result<(), DiskRefusal> {
    paths::map_files(metadata)?;
    if directory.exists() {
        return Ok(());
    }
    let needed_bytes = metadata
        .files
        .iter()
        .filter(|file| !file.padding)
        .map(|file| file.size_bytes)
        .sum();
    // The directory does not exist yet, so its nearest existing ancestor's
    // filesystem is the one its files go to.
    let existing = directory
        .ancestors()
        .find(|ancestor| ancestor.exists())
        .unwrap_or(directory);
    let available_bytes = fs4::available_space(existing)?;
    if available_bytes < needed_bytes {
        return Err(DiskRefusal::InsufficientStorage {
            needed_bytes,
            available_bytes,
        });
    }
    Ok(())
}

/// Creates a [`DiskStorage`] for each torrent added with it, in the
/// directory [`expect`](Self::expect) named for the torrent.
#[derive(Clone, Default)]
pub struct DiskStorageFactory {
    inspection_budget: Option<usize>,
    // Torrents about to be added, by info hash.
    expected: Arc<Mutex<HashMap<Id20, Expected>>>,
    // Torrents whose storage opened, until the engine takes their files.
    opened: Arc<Mutex<HashMap<Id20, Arc<DiskFiles>>>>,
}

/// Where a torrent about to be added keeps its files, and its bitfield.
struct Expected {
    info_hash: Id20,
    directory: PathBuf,
    // `None` for the pieces the bitfield beside the directory records, or
    // none for a new directory.
    bits: Option<Vec<u8>>,
    opened: Arc<Mutex<HashMap<Id20, Arc<DiskFiles>>>>,
}

impl DiskStorageFactory {
    pub(crate) fn with_inspection_budget(mut self, budget: Option<usize>) -> Self {
        self.inspection_budget = budget;
        self
    }

    /// Creates a factory that expects no torrent yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes the next torrent added with `info_hash` keep its files in
    /// `directory`, with `bits` as its resume bitfield, or the pieces it
    /// already records for `None`.
    pub fn expect(
        &self,
        info_hash: Id20,
        directory: PathBuf,
        bits: Option<Vec<u8>>,
    ) -> anyhow::Result<()> {
        let expected = Expected {
            info_hash,
            directory,
            bits,
            opened: self.opened.clone(),
        };
        self.expected
            .lock()
            .map_err(|_| anyhow::anyhow!("the factory was poisoned"))?
            .insert(info_hash, expected);
        Ok(())
    }

    /// A canceled magnet lookup can stop before either factory handoff.
    /// Call only after the lookup and any unpublished registration drain.
    pub(crate) fn discard_pending(&self, info_hash: Id20) -> anyhow::Result<()> {
        self.expected
            .lock()
            .map_err(|_| anyhow::anyhow!("the factory was poisoned"))?
            .remove(&info_hash);
        self.take_opened(info_hash)?;
        Ok(())
    }

    /// Takes the files of the torrent with `info_hash` once its storage
    /// opened them.
    pub fn take_opened(&self, info_hash: Id20) -> anyhow::Result<Option<Arc<DiskFiles>>> {
        Ok(self
            .opened
            .lock()
            .map_err(|_| anyhow::anyhow!("the factory was poisoned"))?
            .remove(&info_hash))
    }

    /// The factory boxed for librqbit.
    pub fn into_boxed(self) -> BoxStorageFactory {
        self.boxed()
    }
}

impl StorageFactory for DiskStorageFactory {
    type Storage = DiskStorage;

    fn create(
        &self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<DiskStorage> {
        let expected = self
            .expected
            .lock()
            .map_err(|_| anyhow::anyhow!("the factory was poisoned"))?
            .remove(&shared.info_hash)
            .context("the torrent was added for disk storage without a directory")?;
        crate::inspect::admit(metadata, self.inspection_budget)?;
        Ok(DiskStorage {
            pending: Some(expected),
            files: RwLock::new(None),
            writes_closed: AtomicBool::new(false),
        })
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

/// A disk torrent's open files and resume bitfield.
pub struct DiskFiles {
    // One per file in metadata order; `None` for a padding file.
    files: Vec<Option<File>>,
    bitfield: ResumeBitfield,
    // Records a runtime read, data write, or resume bitfield write failure.
    failed: AtomicBool,
    // Counting failures starts after the initial check, which can read
    // missing data.
    armed: AtomicBool,
    report_failure: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    fail_bitfield_writes: AtomicBool,
}

impl DiskFiles {
    /// Creates `directory` and the files `metadata` lists in it, keeping
    /// any data they hold, and replaces the resume bitfield beside it with
    /// `bits`.
    pub fn open(
        directory: &Path,
        metadata: &ReportedMetadata,
        bits: &[u8],
    ) -> anyhow::Result<Self> {
        let paths = paths::map_files(metadata)?;
        let mut files = Vec::with_capacity(paths.len());
        for path in paths {
            let Some(path) = path else {
                files.push(None);
                continue;
            };
            let path = directory.join(path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .with_context(|| format!("opening {}", path.display()))?;
            files.push(Some(file));
        }
        let bitfield = ResumeBitfield::create(&bitfield::path_for(directory), bits)
            .context("writing the resume bitfield")?;
        Ok(Self {
            files,
            bitfield,
            failed: AtomicBool::new(false),
            armed: AtomicBool::new(false),
            report_failure: Mutex::new(None),
            #[cfg(test)]
            fail_bitfield_writes: AtomicBool::new(false),
        })
    }

    fn file(&self, file_id: usize) -> anyhow::Result<Option<&File>> {
        Ok(self
            .files
            .get(file_id)
            .with_context(|| format!("the torrent has no file {file_id}"))?
            .as_ref())
    }

    /// Fills `buf` from `offset` in file `file_id`; a padding file reads as
    /// zeros.
    pub fn read(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        match self.file(file_id)? {
            Some(file) => Ok(file.read_exact_at(buf, offset)?),
            None => {
                buf.fill(0);
                Ok(())
            }
        }
    }

    /// Writes `buf` at `offset` in file `file_id`; a padding file keeps
    /// nothing.
    pub fn write(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        match self.file(file_id)? {
            Some(file) => Ok(file.write_all_at(buf, offset)?),
            None => Ok(()),
        }
    }

    /// Sets file `file_id`'s length without writing data, so it stays sparse
    /// where the filesystem allows.
    pub fn set_length(&self, file_id: usize, length: u64) -> anyhow::Result<()> {
        if let Some(file) = self.file(file_id)? {
            file.set_len(length)?;
        }
        Ok(())
    }

    /// Writes the bytes of verified piece `piece` of a torrent laid out as
    /// `layout` to the files it spans, and records it in the bitfield.
    pub(crate) fn write_piece(
        &self,
        layout: &Layout,
        piece: u32,
        bytes: &[u8],
    ) -> anyhow::Result<()> {
        for (file_id, offset, range) in layout.piece_spans(piece)? {
            self.write(file_id, offset, &bytes[range])?;
        }
        Ok(self.bitfield.set(piece)?)
    }

    /// Reads piece `piece` of a torrent laid out as `layout` into `buf`.
    pub(crate) fn read_piece(
        &self,
        layout: &Layout,
        piece: u32,
        buf: &mut [u8],
    ) -> anyhow::Result<()> {
        for (file_id, offset, range) in layout.piece_spans(piece)? {
            self.read(file_id, offset, &mut buf[range])?;
        }
        Ok(())
    }

    /// Whether a runtime disk read or write failed.
    pub fn has_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// Makes later failed reads and writes fail the torrent, once its first
    /// check has finished.
    pub fn arm_failures(&self) {
        self.armed.store(true, Ordering::Release);
    }

    /// Reports the first runtime failure once the adapter has published the
    /// torrent, including a failure that arrived while it was starting.
    pub(crate) fn report_failure_with(&self, report: impl FnOnce() + Send + 'static) {
        let mut registered = self
            .report_failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if self.has_failed() {
            drop(registered);
            report();
        } else {
            *registered = Some(Box::new(report));
        }
    }

    fn record<T>(&self, result: anyhow::Result<T>) -> anyhow::Result<T> {
        if result.is_err() && self.armed.load(Ordering::Acquire) {
            let report = {
                let mut registered = self
                    .report_failure
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                self.failed.store(true, Ordering::Release);
                registered.take()
            };
            if let Some(report) = report {
                report();
            }
        }
        result
    }

    #[cfg(test)]
    pub(crate) fn fail_bitfield_writes(&self) {
        self.fail_bitfield_writes.store(true, Ordering::Release);
    }

    fn record_completed_piece(&self, piece: ValidPieceIndex) -> anyhow::Result<()> {
        #[cfg(test)]
        if self.fail_bitfield_writes.load(Ordering::Acquire) {
            return self.record(Err(anyhow::anyhow!(
                "an injected resume bitfield write failure"
            )));
        }
        self.record(self.bitfield.set(piece.get()).map_err(Into::into))
    }

    /// The resume bitfield.
    pub fn bitfield(&self) -> &ResumeBitfield {
        &self.bitfield
    }

    /// Makes the files' data and the resume bitfield durable.
    pub fn flush(&self) -> anyhow::Result<()> {
        for file in self.files.iter().flatten() {
            file.sync_data()?;
        }
        Ok(self.bitfield.flush()?)
    }
}

/// librqbit storage over a torrent's [`DiskFiles`].
pub struct DiskStorage {
    // Taken by `init`.
    pending: Option<Expected>,
    // Absent until `init`, and once a later state of the torrent took them.
    files: RwLock<Option<Arc<DiskFiles>>>,
    writes_closed: AtomicBool,
}

impl DiskStorage {
    fn files(&self) -> anyhow::Result<Arc<DiskFiles>> {
        self.files
            .read()
            .map_err(|_| anyhow::anyhow!("the storage was poisoned"))?
            .clone()
            .context("the storage is not open, or a later state of the torrent took it")
    }

    fn with_writable_files<T>(
        &self,
        operation: impl FnOnce(&DiskFiles) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        // Keep the read guard through the write. Handing storage to the
        // resumed torrent must wait for every write to the old files.
        let guard = self
            .files
            .read()
            .map_err(|_| anyhow::anyhow!("the storage was poisoned"))?;
        anyhow::ensure!(
            !self.writes_closed.load(Ordering::Relaxed),
            "disk writes are closed"
        );
        let files = guard
            .as_ref()
            .context("the storage is not open, or a later state of the torrent took it")?;
        operation(files)
    }
}

impl TorrentStorage for DiskStorage {
    fn init(
        &mut self,
        _shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<()> {
        let expected = self
            .pending
            .take()
            .context("the storage was opened already")?;
        let reported = inspect::reported_metadata(&metadata.info);
        // A magnet URI's files are checked only now that its metadata
        // arrived; the error says why, for the engine to report.
        check(&expected.directory, &reported)?;
        let pieces = metadata.lengths().total_pieces();
        let bits = match expected.bits {
            Some(bits) => bits,
            None => bitfield::load(&bitfield::path_for(&expected.directory), pieces)?
                .unwrap_or_else(|| vec![0; bitfield::bitfield_bytes(pieces)]),
        };
        let files = Arc::new(DiskFiles::open(&expected.directory, &reported, &bits)?);
        expected
            .opened
            .lock()
            .map_err(|_| anyhow::anyhow!("the factory was poisoned"))?
            .insert(expected.info_hash, files.clone());
        *self
            .files
            .write()
            .map_err(|_| anyhow::anyhow!("the storage was poisoned"))? = Some(files);
        Ok(())
    }

    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        let files = self.files()?;
        files.record(files.read(file_id, offset, buf))
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        self.with_writable_files(|files| files.record(files.write(file_id, offset, buf)))
    }

    // TorrPlay deletes a torrent's directory itself, after closing its
    // files.
    fn remove_file(&self, _file_id: usize, _filename: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn remove_directory_if_empty(&self, _path: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn ensure_file_length(&self, file_id: usize, length: u64) -> anyhow::Result<()> {
        self.with_writable_files(|files| files.set_length(file_id, length))
    }

    fn quiesce_writes(&self) {
        let _guard = self.files.write().unwrap_or_else(PoisonError::into_inner);
        self.writes_closed.store(true, Ordering::Relaxed);
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        let files = self
            .files
            .write()
            .map_err(|_| anyhow::anyhow!("the storage was poisoned"))?
            .take()
            .context("the storage was already taken")?;
        Ok(Box::new(DiskStorage {
            pending: None,
            files: RwLock::new(Some(files)),
            writes_closed: AtomicBool::new(false),
        }))
    }

    fn on_piece_completed(&self, piece: ValidPieceIndex) -> anyhow::Result<()> {
        self.files()?.record_completed_piece(piece)
    }
}

#[cfg(test)]
mod tests {
    use torrplay_core::metadata::ReportedFile;

    use super::*;

    fn metadata() -> ReportedMetadata {
        let file = |path: &[&str], size_bytes, padding| ReportedFile {
            path: path.iter().map(|part| part.as_bytes().to_vec()).collect(),
            size_bytes,
            padding,
        };
        ReportedMetadata {
            name: b"Example".to_vec(),
            files: vec![
                file(&["Example", "a?.bin"], 10, false),
                file(&["Example", ".pad", "6"], 6, true),
                file(&["Example", "sub", "b.bin"], 8, false),
            ],
        }
    }

    #[test]
    fn files_open_at_their_mapped_paths_and_keep_their_data() {
        let dir = tempfile::tempdir().unwrap();
        let torrent = dir.path().join("trr_x");
        let files = DiskFiles::open(&torrent, &metadata(), &[0]).unwrap();
        files.write(0, 2, b"abc").unwrap();
        files.write(2, 0, b"12345678").unwrap();
        files.write(1, 0, b"ignored").unwrap();
        files.set_length(0, 10).unwrap();
        files.flush().unwrap();
        drop(files);

        assert!(torrent.join("Example").join("a%3F.bin").is_file());
        assert!(
            !torrent.join("Example").join(".pad").exists(),
            "padding files have no file"
        );
        let files = DiskFiles::open(&torrent, &metadata(), &[0]).unwrap();
        let mut read = [0; 5];
        files.read(0, 1, &mut read).unwrap();
        assert_eq!(
            &read, b"\0abc\0",
            "data survives reopening, holes read as zeros"
        );
        let mut padding = [1; 6];
        files.read(1, 0, &mut padding).unwrap();
        assert_eq!(padding, [0; 6]);
        let mut past_end = [0; 4];
        assert!(
            files.read(2, 6, &mut past_end).is_err(),
            "a read past the end of a file fails"
        );
    }

    #[test]
    fn pieces_completed_reach_the_resume_bitfield() {
        let dir = tempfile::tempdir().unwrap();
        let torrent = dir.path().join("trr_x");
        let files = DiskFiles::open(&torrent, &metadata(), &[0b0100_0000]).unwrap();
        files.bitfield().set(0).unwrap();
        files.flush().unwrap();
        assert_eq!(
            bitfield::load(&bitfield::path_for(&torrent), 3).unwrap(),
            Some(vec![0b1100_0000])
        );
    }

    #[test]
    fn disk_handoff_orders_old_writes_before_resumed_writes() {
        use std::sync::mpsc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let files = DiskFiles::open(&dir.path().join("trr_x"), &metadata(), &[0]).unwrap();
        let storage = DiskStorage {
            pending: None,
            files: RwLock::new(Some(Arc::new(files))),
            writes_closed: AtomicBool::new(false),
        };
        std::thread::scope(|scope| {
            let (entered, writing) = mpsc::channel();
            let (release, waiting) = mpsc::channel();
            let old_write = scope.spawn(|| {
                storage.with_writable_files(move |files| {
                    entered.send(())?;
                    waiting.recv_timeout(Duration::from_secs(3))?;
                    files.write(0, 0, &[1])
                })
            });
            writing.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(matches!(
                storage.files.try_write(),
                Err(std::sync::TryLockError::WouldBlock)
            ));

            let handoff = scope.spawn(|| {
                storage.quiesce_writes();
                assert!(storage.pwrite_all(0, 0, &[3]).is_err());
                storage.take()
            });
            release.send(()).unwrap();
            old_write.join().unwrap().unwrap();
            let resumed = handoff.join().unwrap().unwrap();
            resumed.pwrite_all(0, 0, &[2]).unwrap();
            assert!(storage.pwrite_all(0, 0, &[3]).is_err());
            let mut value = [0];
            resumed.pread_exact(0, 0, &mut value).unwrap();
            assert_eq!(value, [2]);
        });
    }

    #[test]
    fn a_resume_bitfield_write_error_fails_the_disk_storage() {
        let dir = tempfile::tempdir().unwrap();
        let torrent = dir.path().join("trr_x");
        let mut files = DiskFiles::open(&torrent, &metadata(), &[0]).unwrap();
        files
            .bitfield
            .reopen_read_only(&bitfield::path_for(&torrent))
            .unwrap();
        files.arm_failures();
        let files = Arc::new(files);
        let storage = DiskStorage {
            pending: None,
            files: RwLock::new(Some(files.clone())),
            writes_closed: AtomicBool::new(false),
        };
        let piece = librqbit_core::lengths::Lengths::new(16_384, 16_384)
            .unwrap()
            .validate_piece_index(0)
            .unwrap();
        assert!(storage.on_piece_completed(piece).is_err());
        assert!(files.has_failed());
        assert_eq!(files.bitfield().bits(), [0]);
    }

    #[test]
    fn files_the_mapping_refuses_are_never_created() {
        let dir = tempfile::tempdir().unwrap();
        let mut colliding = metadata();
        colliding.files[2].path = vec![b"Example".to_vec(), b"A?.bin".to_vec()];
        assert!(DiskFiles::open(&dir.path().join("trr_x"), &colliding, &[0]).is_err());
        assert!(!dir.path().join("trr_x").exists());
    }
}
