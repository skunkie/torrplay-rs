// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::io;
use std::process::{Child, Command, ExitStatus};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const TERMINATION_TIMEOUT: Duration = Duration::from_secs(1);

fn wait_until(child: &mut Child, deadline: Instant) -> io::Result<Option<ExitStatus>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        thread::sleep(remaining.min(POLL_INTERVAL));
    }
}

fn wait_for_probe(child: &mut Child, timeout: Duration) -> io::Result<ExitStatus> {
    let result = wait_until(child, Instant::now() + timeout);
    if let Ok(Some(status)) = result {
        return Ok(status);
    }

    // Terminating a Windows child is asynchronous. Bound the wait for its
    // exit as well, and handle a process exiting just before kill.
    let termination = child.kill();
    if wait_until(child, Instant::now() + TERMINATION_TIMEOUT)?.is_none() {
        termination?;
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the listener probe did not exit after termination",
        ));
    }
    result?.ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "the listener probe timed out"))
}

#[derive(Default)]
pub(crate) struct ProbeProcess {
    child: Option<Child>,
}

impl ProbeProcess {
    pub(crate) fn run(
        &mut self,
        command: &mut Command,
        timeout: Duration,
    ) -> io::Result<ExitStatus> {
        // A timeout can return while Windows is still terminating the child.
        // Keep its handle until the OS confirms exit.
        if let Some(child) = &mut self.child
            && child.try_wait()?.is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "the previous listener probe is still running",
            ));
        }
        let child = self.child.insert(command.spawn()?);
        let result = wait_for_probe(child, timeout);
        if child.try_wait().is_ok_and(|status| status.is_some()) {
            self.child = None;
        }
        result
    }
}

pub(crate) struct Probe<Request, Reply> {
    requests: SyncSender<(Instant, Request, SyncSender<Reply>)>,
}

impl<Request: Send + 'static, Reply: Send + 'static> Probe<Request, Reply> {
    pub(crate) fn start(
        mut read: impl FnMut(Request) -> Reply + Send + 'static,
    ) -> io::Result<Self> {
        let (requests, pending) = mpsc::sync_channel::<(Instant, Request, SyncSender<Reply>)>(4);
        // A stuck system call can occupy one worker, so retries cannot create
        // new threads or build an unbounded queue behind it.
        thread::Builder::new()
            .name("torrplay-listener-probe".into())
            .spawn(move || {
                while let Ok((deadline, request, reply)) = pending.recv() {
                    if Instant::now() < deadline {
                        let _ = reply.send(read(request));
                    }
                }
            })?;
        Ok(Self { requests })
    }

    pub(crate) fn query(&self, request: Request, timeout: Duration) -> io::Result<Reply> {
        let deadline = Instant::now() + timeout;
        let (reply, response) = mpsc::sync_channel(1);
        self.requests
            .try_send((deadline, request, reply))
            .map_err(|error| match error {
                TrySendError::Full(_) => io::ErrorKind::WouldBlock,
                TrySendError::Disconnected(_) => io::ErrorKind::BrokenPipe,
            })?;
        response
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|error| match error {
                RecvTimeoutError::Timeout => io::ErrorKind::TimedOut.into(),
                RecvTimeoutError::Disconnected if Instant::now() >= deadline => {
                    io::ErrorKind::TimedOut.into()
                }
                RecvTimeoutError::Disconnected => io::ErrorKind::BrokenPipe.into(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    #[ignore = "child fixture for the stalled probe regression"]
    fn stalled_probe_fixture() {
        thread::sleep(Duration::from_secs(5));
    }

    fn start_stalled_probe() -> io::Result<Child> {
        let (_, test_module) = module_path!()
            .split_once("::")
            .unwrap_or(("", module_path!()));
        let fixture = format!("{test_module}::stalled_probe_fixture");
        Command::new(std::env::current_exe()?)
            .args(["--ignored", "--exact", &fixture])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    }

    #[test]
    fn stalled_probe_times_out_and_is_reaped() -> io::Result<()> {
        let mut child = start_stalled_probe()?;
        let started = Instant::now();
        let result = wait_for_probe(&mut child, Duration::from_millis(100));
        let elapsed = started.elapsed();
        assert!(
            child.try_wait()?.is_some(),
            "the probe child is still running"
        );
        assert!(result.is_err_and(|error| error.kind() == io::ErrorKind::TimedOut));
        assert!(elapsed < Duration::from_secs(3), "probe took {elapsed:?}");
        Ok(())
    }

    #[test]
    fn live_probe_blocks_replacement_until_it_exits() -> io::Result<()> {
        let child = start_stalled_probe()?;
        let original_id = child.id();
        let mut process = ProbeProcess { child: Some(child) };
        let mut replacement = Command::new(std::env::current_exe()?);
        replacement
            .arg("--list")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let blocked = process.run(&mut replacement, Duration::from_secs(2));
        let child = process
            .child
            .as_mut()
            .ok_or_else(|| io::Error::other("lost the probe handle"))?;
        let id = child.id();
        let _ = wait_for_probe(child, Duration::ZERO);
        assert_eq!(id, original_id);
        assert!(blocked.is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock));
        assert!(
            child.try_wait()?.is_some(),
            "the original probe is still running"
        );
        assert!(
            process
                .run(&mut replacement, Duration::from_secs(2))?
                .success()
        );
        assert!(
            process.child.is_none(),
            "the replacement handle was not released"
        );
        Ok(())
    }

    #[test]
    fn stalled_service_status_releases_the_caller() -> io::Result<()> {
        let (started, entered) = mpsc::sync_channel(1);
        let (release, blocked) = mpsc::sync_channel(1);
        let mut first = true;
        let probe = Probe::start(move |value| {
            if std::mem::take(&mut first) {
                let _ = started.send(());
                let _ = blocked.recv_timeout(Duration::from_secs(5));
            }
            value
        })?;
        thread::scope(|scope| {
            let first_result = scope.spawn(|| probe.query(41, Duration::from_secs(1)));
            entered
                .recv_timeout(Duration::from_secs(2))
                .map_err(io::Error::other)?;
            let result = first_result
                .join()
                .map_err(|_| io::Error::other("probe caller panicked"))?;
            assert!(result.is_err_and(|error| error.kind() == io::ErrorKind::TimedOut));
            release.send(()).map_err(io::Error::other)?;
            assert_eq!(probe.query(42, Duration::from_secs(2))?, 42);
            Ok(())
        })
    }
}
