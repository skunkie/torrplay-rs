// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::io::{self, Read};
use std::process::ChildStdout;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use anyhow::{Context as _, Result, bail};
use gpui::RenderImage;
use image::{Frame, RgbaImage};
use smol::channel::Sender;

// Each tightly packed BGRA frame starts with little-endian u16 dimensions.
const LONG_EDGE_MAX_PIXELS: u32 = 1280;
const SHORT_EDGE_MAX_PIXELS: u32 = 720;

struct SurfaceFrame {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

fn read_frame(pipe: &mut impl Read, mut pixels: Vec<u8>) -> Result<Option<SurfaceFrame>> {
    let mut dimensions = [0; 4];
    let count = loop {
        match pipe.read(&mut dimensions) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => break result.context("read libmpv frame header")?,
        }
    };
    if count == 0 {
        return Ok(None);
    }
    pipe.read_exact(&mut dimensions[count..])
        .context("read the rest of the libmpv frame header")?;
    let width = u32::from(u16::from_le_bytes([dimensions[0], dimensions[1]]));
    let height = u32::from(u16::from_le_bytes([dimensions[2], dimensions[3]]));
    if width == 0
        || height == 0
        || width.max(height) > LONG_EDGE_MAX_PIXELS
        || width.min(height) > SHORT_EDGE_MAX_PIXELS
    {
        bail!("invalid libmpv frame dimensions");
    }
    pixels.resize((width * height * 4) as usize, 0);
    pipe.read_exact(&mut pixels)
        .context("read libmpv frame pixels")?;
    Ok(Some(SurfaceFrame {
        width,
        height,
        pixels,
    }))
}

pub(crate) struct SurfaceFrames {
    ready: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<SurfaceFrame>>>,
    reader: Option<JoinHandle<Result<()>>>,
}

impl SurfaceFrames {
    pub(crate) fn start(pipe: ChildStdout, frame_ready: Sender<()>) -> io::Result<Self> {
        let latest = Arc::new(Mutex::new(None));
        let ready = Arc::new(AtomicBool::new(false));
        let signal = ready.clone();
        let output = latest.clone();
        let reader = thread::Builder::new()
            .name("mpv-surface-frames".into())
            .spawn(move || receive_frames(pipe, &signal, &output, &frame_ready))?;
        Ok(Self {
            ready,
            latest,
            reader: Some(reader),
        })
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub(crate) fn poll_finished(&mut self) -> Result<bool> {
        if self
            .reader
            .as_ref()
            .is_some_and(|reader| !reader.is_finished())
        {
            return Ok(false);
        }
        if let Some(reader) = self.reader.take() {
            reader
                .join()
                .map_err(|_| anyhow::anyhow!("libmpv frame reader panicked"))??;
        }
        Ok(true)
    }

    pub(crate) fn take(&self) -> Option<Arc<RenderImage>> {
        let frame = self.latest.lock().ok()?.take()?;
        let image = RgbaImage::from_raw(frame.width, frame.height, frame.pixels)?;
        // RenderImage expects BGRA even though its image buffer type is named RgbaImage.
        Some(Arc::new(RenderImage::new(vec![Frame::new(image)])))
    }
}

fn receive_frames(
    mut pipe: impl Read,
    ready: &AtomicBool,
    latest: &Mutex<Option<SurfaceFrame>>,
    frame_ready: &Sender<()>,
) -> Result<()> {
    let mut marker = [0];
    pipe.read_exact(&mut marker)
        .context("read libmpv renderer readiness")?;
    if marker != *b"R" {
        bail!("invalid libmpv renderer readiness marker");
    }
    ready.store(true, Ordering::Release);
    let _ = frame_ready.try_send(());
    let mut buffer = Vec::new();
    while let Some(frame) = read_frame(&mut pipe, buffer)? {
        let mut latest = latest
            .lock()
            .map_err(|_| anyhow::anyhow!("libmpv frame buffer poisoned"))?;
        // Keep just the newest unread frame and coalesce pending notifications.
        let previous = latest.replace(frame);
        drop(latest);
        buffer = previous.map_or_else(Vec::new, |previous| previous.pixels);
        let _ = frame_ready.try_send(());
    }
    Ok(())
}

impl Drop for SurfaceFrames {
    fn drop(&mut self) {
        // Playback reaps the helper before dropping this reader, so stdout is closed.
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{SurfaceFrame, read_frame, receive_frames};
    use smol::channel;
    use std::io;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn wakes_on_readiness_coalesces_frames_and_rearms_after_consumption() {
        struct FrameStream<'a> {
            bytes: io::Cursor<&'a [u8]>,
            before_read: &'a dyn Fn(u64),
        }

        impl io::Read for FrameStream<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                // Let the consumer drain notifications at defined points in the stream.
                (self.before_read)(self.bytes.position());
                self.bytes.read(buffer)
            }
        }

        const AFTER_READY: u64 = 1;
        const AFTER_TWO_FRAMES: u64 = AFTER_READY + 2 * 8;
        let ready = AtomicBool::new(false);
        let latest = Mutex::new(None::<SurfaceFrame>);
        let (wake, notifications) = channel::bounded(1);
        let stream = FrameStream {
            bytes: io::Cursor::new(&[
                b'R', 1, 0, 1, 0, 1, 2, 3, 255, 1, 0, 1, 0, 4, 5, 6, 255, 1, 0, 1, 0, 7, 8, 9, 255,
            ]),
            before_read: &|offset| match offset {
                AFTER_READY => {
                    assert!(ready.load(Ordering::Acquire));
                    assert!(latest.lock().unwrap().is_none());
                    assert_eq!(
                        notifications.try_recv(),
                        Ok(()),
                        "readiness wakes the player"
                    );
                }
                AFTER_TWO_FRAMES => {
                    assert_eq!(notifications.try_recv(), Ok(()), "frames wake the player");
                    assert!(notifications.try_recv().is_err());
                    let frame = latest.lock().unwrap().take().unwrap();
                    assert_eq!(frame.pixels, [4, 5, 6, 255]);
                }
                _ => {}
            },
        };
        receive_frames(stream, &ready, &latest, &wake).expect("clean end of the frame stream");
        assert_eq!(
            notifications.try_recv(),
            Ok(()),
            "a later frame wakes the player again"
        );
        assert!(notifications.try_recv().is_err());
        let frame = latest.into_inner().unwrap().unwrap();
        assert_eq!(frame.pixels, [7, 8, 9, 255]);
    }

    #[test]
    fn reads_each_frames_own_dimensions_and_pixels() {
        let mut pipe = &[
            2, 0, 1, 0, 1, 2, 3, 255, 4, 5, 6, 255, 1, 0, 1, 0, 7, 8, 9, 255,
        ][..];
        let first = read_frame(&mut pipe, Vec::new())
            .unwrap()
            .expect("first frame");
        assert_eq!((first.width, first.height), (2, 1));
        assert_eq!(first.pixels, [1, 2, 3, 255, 4, 5, 6, 255]);
        let second = read_frame(&mut pipe, first.pixels)
            .unwrap()
            .expect("second frame");
        assert_eq!((second.width, second.height), (1, 1));
        assert_eq!(second.pixels, [7, 8, 9, 255]);
        assert!(pipe.is_empty());
    }

    #[test]
    fn rejects_frame_sizes_outside_the_surface_budget() {
        for mut header in [&[0, 0, 1, 0][..], &[1, 5, 1, 0], &[209, 2, 209, 2]] {
            let result = read_frame(&mut header, Vec::new());
            assert_eq!(
                result.err().map(|error| error.to_string()).as_deref(),
                Some("invalid libmpv frame dimensions")
            );
        }
    }
}
