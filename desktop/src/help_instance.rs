// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Atomic ownership and focus notifications for the macOS Help viewer.

use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_INTERVAL: Duration = Duration::from_millis(250);
const FOCUS_REQUEST: [u8; 1] = [0];
const FOCUS_ACK: [u8; 1] = [1];

pub(crate) struct FocusRequest {
    socket: UnixDatagram,
    sender: SocketAddr,
}

impl FocusRequest {
    pub(crate) fn acknowledge(self) {
        let _ = self.socket.send_to_addr(&FOCUS_ACK, &self.sender);
    }
}

pub(crate) struct Instance {
    socket: UnixDatagram,
    path: PathBuf,
    stop: Arc<AtomicBool>,
    listener: Option<JoinHandle<()>>,
    _owner: File,
}

impl Instance {
    #[cfg(all(target_os = "macos", any(feature = "engine", feature = "macos-help")))]
    pub(crate) fn open(identifier: &str) -> io::Result<Option<Self>> {
        // A per-user directory under /tmp keeps paths below sockaddr_un's
        // limit even when the user has a long home or temporary directory.
        let uid = rustix::process::getuid().as_raw();
        let directory = Path::new("/tmp").join(format!("torrplay-help-{uid}"));
        Self::open_in(&directory, identifier)
    }

    fn open_in(directory: &Path, identifier: &str) -> io::Result<Option<Self>> {
        match DirBuilder::new().mode(0o700).create(directory) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            result => result?,
        }
        let metadata = directory.symlink_metadata()?;
        if !metadata.is_dir()
            || metadata.uid() != rustix::process::getuid().as_raw()
            || metadata.mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the Help instance directory is not private",
            ));
        }

        let path = directory.join(format!("{identifier}.sock"));
        let owner = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(directory.join(format!("{identifier}.lock")))?;
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        match owner.try_lock() {
            Ok(()) => (),
            Err(TryLockError::Error(error)) => return Err(error),
            Err(TryLockError::WouldBlock) => {
                if forward_focus(&owner, &path, directory, deadline)? {
                    return Ok(None);
                }
            }
        }

        // Only the file-lock owner may replace or remove the socket. Keep the
        // lock file in place so all subsequent launches arbitrate on its inode.
        match fs::remove_file(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            result => result?,
        }
        let socket = UnixDatagram::bind(&path)?;
        let instance = Self {
            socket,
            path,
            stop: Arc::new(AtomicBool::new(false)),
            listener: None,
            _owner: owner,
        };
        instance.socket.set_read_timeout(Some(POLL_INTERVAL))?;
        Ok(Some(instance))
    }

    pub(crate) fn listen(
        &mut self,
        mut focus: impl FnMut(FocusRequest) + Send + 'static,
    ) -> io::Result<()> {
        let socket = self.socket.try_clone()?;
        let stop = Arc::clone(&self.stop);
        self.listener = Some(thread::Builder::new().name("help-focus".into()).spawn(
            move || {
                let mut message = [0];
                while !stop.load(Ordering::Relaxed) {
                    match socket.recv_from(&mut message) {
                        Ok((1, sender)) if message == FOCUS_REQUEST => {
                            if let Ok(socket) = socket.try_clone() {
                                focus(FocusRequest { socket, sender });
                            }
                        }
                        Ok(_) => (),
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::Interrupted
                                    | io::ErrorKind::WouldBlock
                                    | io::ErrorKind::TimedOut
                            ) => {}
                        Err(error) => {
                            eprintln!("TorrPlay Help: {error}");
                            break;
                        }
                    }
                }
            },
        )?);
        Ok(())
    }
}

/// Return true after the existing window acknowledges focus, or false with
/// the lock acquired if its owner exits before acknowledging.
fn forward_focus(
    owner: &File,
    path: &Path,
    directory: &Path,
    deadline: Instant,
) -> io::Result<bool> {
    let reply = tempfile::Builder::new().prefix("r").tempdir_in(directory)?;
    let socket = UnixDatagram::bind(reply.path().join("reply"))?;
    socket.set_nonblocking(true)?;
    let mut send_at = Instant::now();
    let mut reply = [0];
    loop {
        match owner.try_lock() {
            Ok(()) => return Ok(false),
            Err(TryLockError::Error(error)) => return Err(error),
            Err(TryLockError::WouldBlock) => (),
        }
        let now = Instant::now();
        if now >= send_at {
            match socket.send_to(&FOCUS_REQUEST, path) {
                Ok(_) => send_at = now + RETRY_INTERVAL,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::WouldBlock
                    ) || error.raw_os_error()
                        == Some(rustix::io::Errno::NOBUFS.raw_os_error()) => {}
                Err(error) => return Err(error),
            }
        }
        match socket.recv_from(&mut reply) {
            Ok((1, source)) if reply == FOCUS_ACK && source.as_pathname() == Some(path) => {
                return Ok(true);
            }
            Ok(_) => (),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => (),
            Err(error) => return Err(error),
        }
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the Help instance did not acknowledge a focus request",
            ));
        }
        thread::sleep(POLL_INTERVAL);
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        self.stop.store(true, Ordering::Relaxed);
        if let Some(listener) = self.listener.take()
            && listener.join().is_err()
        {
            eprintln!("TorrPlay Help: focus listener stopped unexpectedly");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn concurrent_launches_wait_for_the_same_viewer() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let socket_dir = directory.path().join("ipc");
        let (focus, focused) = mpsc::channel();
        let open = || -> io::Result<_> {
            let mut instance = Instance::open_in(&socket_dir, "guide")?;
            if let Some(owner) = instance.as_mut() {
                let focus = focus.clone();
                owner.listen(move |request| {
                    let _ = focus.send(());
                    request.acknowledge();
                })?;
            }
            Ok(instance)
        };
        let owner = thread::scope(|threads| {
            let other = threads.spawn(open);
            let first = open()?;
            let second = other.join().expect("competing launch")?;
            match (first, second) {
                (Some(owner), None) | (None, Some(owner)) => Ok::<_, io::Error>(owner),
                _ => panic!("exactly one launch must own the viewer"),
            }
        })?;
        focused
            .recv_timeout(Duration::from_secs(1))
            .expect("queued focus request");
        assert!(Instance::open_in(&socket_dir, "guide")?.is_none());
        focused
            .recv_timeout(Duration::from_secs(1))
            .expect("second focus request");
        drop(owner);
        assert!(Instance::open_in(&socket_dir, "guide")?.is_some());
        Ok(())
    }

    #[test]
    fn an_unacknowledged_launch_takes_over_when_the_owner_exits() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let socket_dir = directory.path().join("ipc");
        let owner = Instance::open_in(&socket_dir, "guide")?.expect("first owner");
        owner
            .socket
            .set_read_timeout(Some(Duration::from_secs(2)))?;
        thread::scope(|threads| {
            let next = threads.spawn(|| Instance::open_in(&socket_dir, "guide"));
            let mut message = [0];
            assert_eq!(owner.socket.recv(&mut message)?, 1);
            drop(owner);
            assert!(next.join().expect("relaunch")?.is_some());
            Ok(())
        })
    }

    #[test]
    fn the_next_owner_recovers_an_abandoned_socket() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let socket_dir = directory.path().join("ipc");
        DirBuilder::new().mode(0o700).create(&socket_dir)?;
        let stale = socket_dir.join("guide.sock");
        drop(UnixDatagram::bind(&stale)?);
        assert!(stale.exists());
        let owner = Instance::open_in(&socket_dir, "guide")?.expect("new owner");
        assert!(stale.exists());
        drop(owner);
        assert!(!stale.exists());
        Ok(())
    }
}
