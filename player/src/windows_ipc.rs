// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::OwnedHandle;
use std::process::{Child, ChildStdin};
use std::time::Instant;

use anyhow::{Context as _, Result};
use interprocess::os::windows::named_pipe::{DuplexPipeStream, pipe_mode::Bytes};
use windows_sys::Win32::{
    Foundation::{ERROR_NO_DATA, ERROR_PIPE_BUSY},
    Storage::FileSystem::FILE_FLAG_OVERLAPPED,
};

use crate::pending_writes::PendingWrites;

pub(crate) struct RendererIpc {
    // Keep the inherited stdin pipe open for the renderer's parent check.
    _owner: ChildStdin,
    path: String,
    stream: Option<DuplexPipeStream<Bytes>>,
    pending: PendingWrites,
}

impl RendererIpc {
    pub fn start(child: &mut Child) -> Result<Self> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|error| anyhow::anyhow!("{error}"))?;
        let name = format!("{:032x}", u128::from_le_bytes(random));
        let mut owner = child
            .stdin
            .take()
            .context("open the renderer's owner pipe")?;
        writeln!(owner, "{name}").context("send the renderer's pipe name")?;
        Ok(Self {
            _owner: owner,
            path: format!(r"\\.\pipe\torrplayer-{name}"),
            stream: None,
            pending: PendingWrites::default(),
        })
    }

    pub fn connect(&mut self) -> Result<bool> {
        if self.stream.is_some() {
            return Ok(true);
        }
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(&self.path)
        {
            Ok(file) => file,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error).context("connect to the renderer pipe"),
        };
        let stream = DuplexPipeStream::try_from(OwnedHandle::from(file))
            .map_err(|error| anyhow::anyhow!("open renderer IPC: {error}"))?;
        stream.set_nonblocking(true)?;
        self.stream = Some(stream);
        Ok(true)
    }

    pub fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self
            .stream
            .as_mut()
            .ok_or(io::ErrorKind::NotConnected)?
            .read(buffer)
        {
            Err(error) if error.raw_os_error() == Some(ERROR_NO_DATA as i32) => {
                Err(io::ErrorKind::WouldBlock.into())
            }
            result => result,
        }
    }

    pub fn enqueue(&mut self, message: &[u8]) -> io::Result<()> {
        self.pending.enqueue(message)
    }

    pub fn flush_pending(&mut self) -> io::Result<()> {
        let stream = self.stream.as_mut().ok_or(io::ErrorKind::NotConnected)?;
        self.pending
            .flush(Instant::now(), |bytes| stream.write(bytes))
    }
}
