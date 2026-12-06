// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Per-installation coordination between offline Help and Windows setup.

#![cfg(any(windows, test))]

use std::fs::{File, TryLockError};
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

const MSI_VIEWERS: [&str; 3] = [
    "torrplay-help.exe",
    "torrplay-client.exe",
    "TorrPlayer/torrplayer.exe",
];
const MSI_MARKER: &str = "torrplay-help.msi-update";
const NSIS_MARKER: &str = "torrplay-help.nsis-update";
const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug)]
pub struct TorrPlayerInUse;

impl std::fmt::Display for TorrPlayerInUse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TorrPlayer is still open")
    }
}

impl std::error::Error for TorrPlayerInUse {}

fn exists(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Both installers publish a gate before checking executable leases.
pub fn updating(executable: &Path) -> io::Result<bool> {
    let directory = executable.parent().ok_or(io::ErrorKind::InvalidInput)?;
    if exists(&directory.join(NSIS_MARKER))? || active_msi_transaction(directory)?.is_some() {
        return Ok(true);
    }
    #[cfg(windows)]
    return windows::preflight_active(executable);
    #[cfg(not(windows))]
    Ok(false)
}

fn active_msi_transaction(directory: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(directory.join(MSI_MARKER)) {
        Ok(contents) => {
            let mut fields = contents.split('|');
            let (Some(product), Some(token), transaction, None) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return Ok(None);
            };
            if product.is_empty() || token.is_empty() {
                return Ok(None);
            }
            #[cfg(windows)]
            if !windows::event_exists(&format!(r"Global\TorrPlay.Help.Msi.{token}"))? {
                return Ok(None);
            }
            Ok(Some(transaction.unwrap_or(product).to_owned()))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Keep Help's executable leased even when the package has missing or
/// unreadable guides and the viewer can only show its recovery dialog.
pub fn viewer_lease(executable: &Path) -> io::Result<File> {
    if updating(executable)? {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let file = File::open(executable)?;
    match file.try_lock_shared() {
        Ok(()) => (),
        Err(TryLockError::WouldBlock) => return Err(io::ErrorKind::WouldBlock.into()),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    if updating(executable)? {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    Ok(file)
}

pub fn begin_msi(
    directory: &Path,
    product: &str,
    transaction: &str,
    timeout: Duration,
) -> io::Result<()> {
    let existed = exists(directory)?;
    std::fs::create_dir_all(directory)?;
    let marker = directory.join(MSI_MARKER);
    if let Some(active) = active_msi_transaction(directory)? {
        // A major upgrade can uninstall the old package inside the new
        // package's transaction. Keep the first owner's rollback action
        // responsible for releasing the gate after the files are restored.
        if active.eq_ignore_ascii_case(transaction) {
            return Ok(());
        }
        return Err(io::ErrorKind::WouldBlock.into());
    }
    remove_marker(&marker)?;
    #[cfg(windows)]
    let (token, owner) = windows::msi_event()?;
    #[cfg(not(windows))]
    let token = "test";
    // NSIS reads the event token as the second field.
    let contents = format!("{product}|{token}|{transaction}");
    let result = (|| {
        File::create_new(&marker)?.write_all(contents.as_bytes())?;
        if exists(&directory.join(NSIS_MARKER))? {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let deadline = Instant::now() + timeout;
        for name in MSI_VIEWERS {
            wait_until_help_closes(&directory.join(name), deadline)?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = remove_marker(&marker);
        if !existed {
            let _ = std::fs::remove_dir(directory);
        }
    } else {
        // The action DLL can unload between calls. Tie the kernel object to its
        // host process so a crash releases it. Commit and rollback unlink the
        // marker, leaving the event unreachable until the host closes it.
        #[cfg(windows)]
        std::mem::forget(owner);
    }
    result
}

/// Keep the early gate active through Windows Installer validation and the
/// deferred file changes. The caller saves the owned event IDs in its
/// execute-sequence property so cancellation and completion can release them.
#[cfg(windows)]
pub fn preflight_msi(
    directory: &Path,
    timeout: Duration,
    record_events: impl FnOnce(&str) -> io::Result<()>,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    let targets = MSI_VIEWERS
        .map(|name| directory.join(name))
        .map(|executable| windows::preflight_event(&executable).map(|event| (executable, event)))
        .into_iter()
        .collect::<io::Result<Vec<_>>>()?;
    for (executable, _) in &targets {
        wait_until_help_closes(executable, deadline)?;
    }
    let events: Vec<_> = targets.into_iter().filter_map(|(_, event)| event).collect();
    let ids = events
        .iter()
        .map(|event| event.identity.as_str())
        .collect::<Vec<_>>();
    record_events(&ids.join("|"))?;
    for event in events {
        event.keep_until_sequence_exit();
    }
    Ok(())
}

#[cfg(windows)]
pub fn release_msi_preflight(ids: &str) -> io::Result<()> {
    let mut error = None;
    for id in ids.split('|').filter(|id| !id.is_empty()) {
        if let Err(reason) = windows::release_preflight_event(id) {
            error.get_or_insert(reason);
        }
    }
    error.map_or(Ok(()), Err)
}

pub fn finish_msi(directory: &Path, product: &str) -> io::Result<()> {
    let marker = directory.join(MSI_MARKER);
    match std::fs::read_to_string(&marker) {
        Ok(owner) if owner.split('|').next() == Some(product) => {
            // Only the package that created the marker can release it. During
            // rollback the replacement's cleanup runs before the old package
            // finishes restoring its files.
            remove_marker(&marker)?;
            // The marker may have kept an otherwise empty install directory alive.
            let _ = std::fs::remove_dir(directory);
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn remove_marker(marker: &Path) -> io::Result<()> {
    match std::fs::remove_file(marker) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn wait_until_help_closes(executable: &Path, deadline: Instant) -> io::Result<()> {
    let file = match File::open(executable) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(
                    POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            Err(TryLockError::WouldBlock) => {
                let timeout = io::ErrorKind::TimedOut;
                return Err(
                    if executable
                        .file_name()
                        .is_some_and(|name| name == "torrplayer.exe")
                    {
                        io::Error::new(timeout, TorrPlayerInUse)
                    } else {
                        timeout.into()
                    },
                );
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

#[cfg(windows)]
mod windows;

#[cfg(all(test, windows))]
mod preflight_tests {
    use super::*;

    #[test]
    fn setup_blocks_reopening_from_preflight_through_deferred_work() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let unrelated = tempfile::tempdir()?;
        let viewer = directory.path().join(MSI_VIEWERS[0]);
        let unrelated_viewer = unrelated.path().join(MSI_VIEWERS[0]);
        std::fs::write(&viewer, b"viewer")?;
        std::fs::write(&unrelated_viewer, b"another viewer")?;

        let mut ids = String::new();
        preflight_msi(directory.path(), Duration::ZERO, |events| {
            ids = events.into();
            Ok(())
        })?;
        assert!(!ids.is_empty());
        assert_eq!(
            viewer_lease(&viewer).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        viewer_lease(&unrelated_viewer)?;

        // An old product's uninstall can validate the same installation
        // inside the new product's execute sequence.
        preflight_msi(directory.path(), Duration::ZERO, |nested| {
            assert!(nested.is_empty());
            release_msi_preflight(nested)
        })?;
        assert!(updating(&viewer)?);

        begin_msi(directory.path(), "product", "product", Duration::ZERO)?;
        assert!(updating(&viewer)?);
        finish_msi(directory.path(), "product")?;
        assert!(updating(&viewer)?);
        release_msi_preflight(&ids)?;
        viewer_lease(&viewer)?;
        Ok(())
    }

    #[test]
    fn preflight_rolls_back_when_the_installer_cannot_record_ownership() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let viewer = directory.path().join(MSI_VIEWERS[0]);
        std::fs::write(&viewer, b"viewer")?;
        let result = preflight_msi(directory.path(), Duration::ZERO, |events| {
            assert!(!events.is_empty());
            assert!(updating(&viewer)?);
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        viewer_lease(&viewer)?;
        Ok(())
    }

    #[test]
    fn failed_preflight_stops_blocking_help() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let viewer = directory.path().join(MSI_VIEWERS[0]);
        std::fs::write(&viewer, b"viewer")?;
        let lease = viewer_lease(&viewer)?;
        let result = preflight_msi(directory.path(), Duration::ZERO, |_| {
            panic!("do not record events after preflight fails")
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        drop(lease);
        assert!(!updating(&viewer)?);
        viewer_lease(&viewer)?;
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn msi_upgrade_keeps_the_gate_until_its_owner_releases_it() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let viewer = directory.path().join(MSI_VIEWERS[0]);
    std::fs::write(&viewer, b"viewer")?;

    begin_msi(directory.path(), "old", "new", Duration::ZERO)?;
    let unrelated = begin_msi(directory.path(), "other", "other", Duration::ZERO);
    assert_eq!(unrelated.unwrap_err().kind(), io::ErrorKind::WouldBlock);

    begin_msi(directory.path(), "new", "new", Duration::ZERO)?;
    assert!(updating(&viewer)?);
    finish_msi(directory.path(), "new")?;
    assert!(updating(&viewer)?);
    finish_msi(directory.path(), "old")?;
    viewer_lease(&viewer)?;
    Ok(())
}

#[cfg(all(test, windows))]
#[test]
fn abandoned_msi_marker_does_not_match_another_setup() -> io::Result<()> {
    let directory = tempfile::tempdir()?;
    let (token, owner) = windows::msi_event()?;
    std::fs::write(
        directory.path().join(MSI_MARKER),
        format!("product|{token}|product"),
    )?;
    assert_eq!(
        active_msi_transaction(directory.path())?.as_deref(),
        Some("product")
    );
    drop(owner);
    let (_other_token, _other_owner) = windows::msi_event()?;
    assert!(active_msi_transaction(directory.path())?.is_none());
    Ok(())
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    fn install(directory: &Path) -> io::Result<()> {
        let path = directory.join(MSI_VIEWERS[0]);
        std::fs::write(path, "viewer")
    }

    #[test]
    fn setup_requests_shutdown_and_gates_only_its_installation() -> io::Result<()> {
        let first = tempfile::tempdir()?;
        let second = tempfile::tempdir()?;
        install(first.path())?;
        install(second.path())?;
        let lease = viewer_lease(&first.path().join(MSI_VIEWERS[0]))?;
        std::thread::scope(|scope| -> io::Result<()> {
            let setup = scope.spawn(|| {
                begin_msi(
                    first.path(),
                    "current product",
                    "current product",
                    Duration::from_secs(2),
                )
            });
            let deadline = Instant::now() + Duration::from_secs(1);
            while !updating(&first.path().join(MSI_VIEWERS[0]))? {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(viewer_lease(&first.path().join(MSI_VIEWERS[0])).is_err());
            viewer_lease(&second.path().join(MSI_VIEWERS[0]))?;
            drop(lease);
            setup.join().expect("setup thread")?;
            assert!(viewer_lease(&first.path().join(MSI_VIEWERS[0])).is_err());
            finish_msi(first.path(), "previous product")?;
            assert!(viewer_lease(&first.path().join(MSI_VIEWERS[0])).is_err());
            finish_msi(first.path(), "current product")?;
            viewer_lease(&first.path().join(MSI_VIEWERS[0]))?;
            Ok(())
        })
    }

    #[test]
    fn timed_out_setup_releases_the_gate_without_changing_help() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        install(directory.path())?;
        let lease = viewer_lease(&directory.path().join(MSI_VIEWERS[0]))?;
        let result = begin_msi(
            directory.path(),
            "current product",
            "current product",
            Duration::ZERO,
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            std::fs::read(directory.path().join(MSI_VIEWERS[0]))?,
            b"viewer"
        );
        drop(lease);
        viewer_lease(&directory.path().join(MSI_VIEWERS[0]))?;
        Ok(())
    }
}
