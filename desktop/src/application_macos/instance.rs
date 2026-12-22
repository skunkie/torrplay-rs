// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

//! Forward a launch only after the running application accepts it.

use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const MAX_REQUEST: usize = 1024 * 1024;
const ACCEPTED: u8 = 1;
const RETRY: u8 = 0;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) struct Request {
    pub arguments: Vec<String>,
    pub directory: String,
}

pub(super) struct Instance {
    socket: UnixListener,
    path: PathBuf,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    _owner: File,
}

impl tauri::Resource for Instance {}

pub(super) fn private_directory() -> io::Result<PathBuf> {
    // Keep Unix socket and retained launch paths short even for a long home directory.
    let uid = rustix::process::getuid().as_raw();
    let directory = Path::new("/tmp").join(format!("torrplay-desktop-{uid}"));
    ensure_private(&directory)?;
    Ok(directory)
}

fn ensure_private(directory: &Path) -> io::Result<()> {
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
            "the desktop instance directory is not private",
        ));
    }
    Ok(())
}

impl Instance {
    pub(super) fn open(identifier: &str, request: &Request) -> io::Result<Option<Self>> {
        Self::open_in(&private_directory()?, identifier, request)
    }

    fn open_in(directory: &Path, identifier: &str, request: &Request) -> io::Result<Option<Self>> {
        ensure_private(directory)?;
        let path = directory.join(format!("{identifier}.sock"));
        let owner = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(directory.join(format!("{identifier}.lock")))?;
        let bytes = serde_json::to_vec(request)?;
        if bytes.len() > MAX_REQUEST {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the launch is too large",
            ));
        }
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match owner.try_lock() {
                Ok(()) => break,
                Err(TryLockError::Error(error)) => return Err(error),
                Err(TryLockError::WouldBlock) => (),
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if forward(&path, &bytes, remaining)? {
                return Ok(None);
            }
            thread::sleep(POLL_INTERVAL.min(remaining));
        }

        // Keep the lock file. Unlinking its inode would allow two owners.
        match fs::remove_file(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            result => result?,
        }
        let socket = UnixListener::bind(&path)?;
        let instance = Self {
            socket,
            path,
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
            _owner: owner,
        };
        instance.socket.set_nonblocking(true)?;
        Ok(Some(instance))
    }

    pub(super) fn listen(
        &mut self,
        mut accept: impl FnMut(Request) -> bool + Send + 'static,
    ) -> io::Result<()> {
        let listener = self.socket.try_clone()?;
        let stop = self.stop.clone();
        self.worker = Some(thread::Builder::new().name("desktop-launch".into()).spawn(move || {
            while !stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if let Err(error) = receive(&mut stream, &mut accept) {
                            tracing::debug!(kind = ?error.kind(), "could not receive a desktop launch");
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL_INTERVAL),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                    Err(error) => {
                        tracing::warn!(kind = ?error.kind(), "desktop launch listener stopped");
                        break;
                    }
                }
            }
        })?);
        Ok(())
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = fs::remove_file(&self.path);
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::warn!("desktop launch listener stopped unexpectedly");
        }
    }
}

fn forward(path: &Path, bytes: &[u8], timeout: Duration) -> io::Result<bool> {
    // socket2 truncates to whole microseconds. A zero timeval disables the timeout.
    if timeout < Duration::from_micros(1) {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the running TorrPlay application did not accept the launch",
        ));
    }
    let exchange = || -> io::Result<bool> {
        // Darwin rejects socket options with EINVAL if the owner closes the
        // connection during takeover. Configure the socket before connecting.
        let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        socket.set_read_timeout(Some(timeout))?;
        socket.set_write_timeout(Some(timeout))?;
        socket.connect(&socket2::SockAddr::unix(path)?)?;
        let mut stream = UnixStream::from(socket);
        stream.write_all(bytes)?;
        if let Err(error) = stream.shutdown(Shutdown::Write)
            && error.kind() != io::ErrorKind::NotConnected
        {
            return Err(error);
        }
        let mut reply = [RETRY];
        stream.read_exact(&mut reply)?;
        Ok(reply[0] == ACCEPTED)
    };
    match exchange() {
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::UnexpectedEof
            ) =>
        {
            Ok(false)
        }
        // A read timeout is ambiguous. Do not resend a launch that might have been accepted.
        result => result,
    }
}

fn receive(stream: &mut UnixStream, accept: &mut impl FnMut(Request) -> bool) -> io::Result<()> {
    // Accepted sockets can inherit the listener's nonblocking mode on macOS.
    // Only the accept loop should poll. Reads must wait up to the deadline.
    stream.set_nonblocking(false)?;
    let timeout = Duration::from_secs(1);
    stream.set_write_timeout(Some(timeout))?;
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "reading the launch timed out",
            ));
        }
        stream.set_read_timeout(Some(remaining))?;
        let count = stream.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..count]);
        if bytes.len() > MAX_REQUEST {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the launch is too large",
            ));
        }
    }
    let request = serde_json::from_slice(&bytes)?;
    let reply = if accept(request) { ACCEPTED } else { RETRY };
    stream.write_all(&[reply])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn forwarding_expires_before_a_socket_timeout_can_round_down_to_zero() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("missing.sock");
        for timeout in [Duration::ZERO, Duration::from_nanos(999)] {
            let error = forward(&path, b"{}", timeout).expect_err("expired launch");
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        }
        // A representable timeout still permits a retry when the socket is absent.
        assert!(!forward(&path, b"{}", Duration::from_micros(1))?);
        Ok(())
    }

    #[test]
    fn an_inherited_nonblocking_stream_waits_for_the_complete_launch() -> io::Result<()> {
        let (mut sender, mut receiver) = UnixStream::pair()?;
        receiver.set_nonblocking(true)?;
        sender.set_read_timeout(Some(TIMEOUT))?;
        sender.write_all(br#"{"arguments":[],"#)?;
        thread::scope(|threads| {
            let rest = threads.spawn(move || -> io::Result<u8> {
                thread::sleep(POLL_INTERVAL);
                sender.write_all(br#""directory":"/example"}"#)?;
                sender.shutdown(Shutdown::Write)?;
                let mut reply = [RETRY];
                sender.read_exact(&mut reply)?;
                Ok(reply[0])
            });
            let result = receive(&mut receiver, &mut |request| {
                request.directory == "/example"
            });
            drop(receiver);
            let reply = rest.join().expect("launch sender");
            result?;
            assert_eq!(reply?, ACCEPTED);
            Ok(())
        })
    }

    #[test]
    fn a_rejected_launch_takes_over_after_the_owner_releases_its_lock() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let directory = temp.path().join("ipc");
        let request = Request {
            arguments: vec![
                "--server".into(),
                "http://192.168.1.12".into(),
                "--allow-lan-http".into(),
            ],
            directory: "/example".into(),
        };
        let mut owner = Instance::open_in(&directory, "test", &request)?.expect("first instance");
        let (send, received) = mpsc::channel();
        let accepting = Arc::new(AtomicBool::new(true));
        let admission = accepting.clone();
        owner.listen(move |request| {
            let admitted = admission.load(Ordering::Acquire);
            let _ = send.send((request, admitted));
            admitted
        })?;
        assert!(Instance::open_in(&directory, "test", &request)?.is_none());
        assert_eq!(
            received.recv_timeout(TIMEOUT).expect("admitted launch"),
            (request.clone(), true)
        );
        accepting.store(false, Ordering::Release);
        thread::scope(|threads| {
            let next = threads.spawn(|| Instance::open_in(&directory, "test", &request));
            assert_eq!(
                received.recv_timeout(TIMEOUT).expect("rejected launch"),
                (request.clone(), false)
            );
            drop(owner);
            assert!(next.join().expect("next launch")?.is_some());
            Ok(())
        })
    }
}
