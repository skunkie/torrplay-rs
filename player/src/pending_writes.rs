// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::collections::VecDeque;
use std::io;
use std::time::{Duration, Instant};

// Allow for escaped startup URLs and commands entered while the pipe is full.
const PENDING_WRITES_MAX_BYTES: usize = 128 * 1024;
const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(crate) struct PendingWrites {
    bytes: VecDeque<u8>,
    stalled_since: Option<Instant>,
}

impl PendingWrites {
    pub fn enqueue(&mut self, message: &[u8]) -> io::Result<()> {
        if message.len() > PENDING_WRITES_MAX_BYTES - self.bytes.len() {
            return Err(io::Error::other("renderer IPC command queue is full"));
        }
        self.bytes.extend(message);
        Ok(())
    }

    pub fn flush(
        &mut self,
        now: Instant,
        write: impl FnOnce(&[u8]) -> io::Result<usize>,
    ) -> io::Result<()> {
        let (bytes, _) = self.bytes.as_slices();
        if bytes.is_empty() {
            return Ok(());
        }
        match write(bytes) {
            Ok(written) if written > 0 => {
                self.bytes.drain(..written);
                self.stalled_since = None;
                return Ok(());
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        if now.duration_since(*self.stalled_since.get_or_insert(now)) >= WRITE_STALL_TIMEOUT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "renderer IPC stopped accepting commands",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_partial_commands_in_order_after_backpressure() -> io::Result<()> {
        let load = format!(
            "[\"loadfile\",\"https://example.invalid/{}\"]\n",
            "a".repeat(16_000)
        );
        let pause = b"[\"set_property\",\"pause\",true]\n";
        let mut pending = PendingWrites::default();
        let mut sent = Vec::new();
        let now = Instant::now();
        pending.enqueue(load.as_bytes())?;
        pending.flush(now, |bytes| {
            sent.extend_from_slice(&bytes[..8192]);
            Ok(8192)
        })?;
        pending.enqueue(pause)?;
        pending.flush(now, |_| Ok(0))?;
        pending.flush(now, |_| Err(io::ErrorKind::WouldBlock.into()))?;
        while !pending.bytes.is_empty() {
            pending.flush(now, |bytes| {
                sent.extend_from_slice(bytes);
                Ok(bytes.len())
            })?;
        }
        assert_eq!(sent, [load.as_bytes(), pause].concat());
        Ok(())
    }

    #[test]
    fn times_out_stalled_writes_from_last_progress() -> io::Result<()> {
        let mut pending = PendingWrites::default();
        let now = Instant::now();
        let before_timeout = now + WRITE_STALL_TIMEOUT - Duration::from_millis(1);
        pending.enqueue(b"command")?;
        pending.flush(now, |_| Ok(0))?;
        pending.flush(before_timeout, |_| Ok(1))?;

        let stalled_again = now + WRITE_STALL_TIMEOUT;
        pending.flush(stalled_again, |_| Ok(0))?;
        pending.flush(
            stalled_again + WRITE_STALL_TIMEOUT - Duration::from_millis(1),
            |_| Ok(0),
        )?;
        let error = pending.flush(stalled_again + WRITE_STALL_TIMEOUT, |_| Ok(0));
        assert!(matches!(error, Err(error) if error.kind() == io::ErrorKind::TimedOut));
        Ok(())
    }

    #[test]
    fn rejects_overflow_without_discarding_queued_bytes() -> io::Result<()> {
        let mut pending = PendingWrites::default();
        let now = Instant::now();
        let message = vec![b'a'; PENDING_WRITES_MAX_BYTES];
        pending.enqueue(&message)?;
        assert!(pending.enqueue(b"extra").is_err());
        pending.flush(now, |bytes| {
            assert_eq!(bytes, message);
            Ok(bytes.len())
        })
    }
}
