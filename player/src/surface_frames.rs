// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::io::{self, Read};
use std::process::ChildStdout;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use gpui::RenderImage;
use image::{Frame, RgbaImage};

// Each tightly packed BGRA frame starts with little-endian u16 dimensions.
const LONG_EDGE: u32 = 1280;
const SHORT_EDGE: u32 = 720;

struct SurfaceFrame {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

fn read_frame(pipe: &mut impl Read, mut pixels: Vec<u8>) -> io::Result<SurfaceFrame> {
    let mut dimensions = [0; 4];
    pipe.read_exact(&mut dimensions)?;
    let width = u32::from(u16::from_le_bytes([dimensions[0], dimensions[1]]));
    let height = u32::from(u16::from_le_bytes([dimensions[2], dimensions[3]]));
    if width == 0 || height == 0 || width.max(height) > LONG_EDGE || width.min(height) > SHORT_EDGE
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid frame dimensions",
        ));
    }
    pixels.resize((width * height * 4) as usize, 0);
    pipe.read_exact(&mut pixels)?;
    Ok(SurfaceFrame {
        width,
        height,
        pixels,
    })
}

pub(crate) struct SurfaceFrames {
    ready: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<SurfaceFrame>>>,
    reader: Option<JoinHandle<()>>,
}

impl SurfaceFrames {
    pub(crate) fn start(mut pipe: ChildStdout) -> io::Result<Self> {
        let latest = Arc::new(Mutex::new(None));
        let ready = Arc::new(AtomicBool::new(false));
        let signal = ready.clone();
        let output = latest.clone();
        let reader = thread::Builder::new()
            .name("mpv-surface-frames".into())
            .spawn(move || {
                let mut marker = [0];
                if pipe.read_exact(&mut marker).is_err() || marker != *b"R" {
                    return;
                }
                signal.store(true, Ordering::Release);
                let mut buffer = Vec::new();
                while let Ok(frame) = read_frame(&mut pipe, buffer) {
                    let Ok(mut output) = output.lock() else { break };
                    // Keep one unread frame. If GPUI falls behind, drop the older frame.
                    buffer = output
                        .replace(frame)
                        .map_or_else(Vec::new, |previous| previous.pixels);
                }
            })?;
        Ok(Self {
            ready,
            latest,
            reader: Some(reader),
        })
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub(crate) fn take(&self) -> Option<Arc<RenderImage>> {
        let frame = self.latest.lock().ok()?.take()?;
        let image = RgbaImage::from_raw(frame.width, frame.height, frame.pixels)?;
        // RenderImage expects BGRA even though its image buffer type is named RgbaImage.
        Some(Arc::new(RenderImage::new(vec![Frame::new(image)])))
    }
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
    use super::read_frame;
    use std::io;

    #[test]
    fn reads_each_frames_own_dimensions_and_pixels() {
        let mut pipe = &[
            2, 0, 1, 0, 1, 2, 3, 255, 4, 5, 6, 255, 1, 0, 1, 0, 7, 8, 9, 255,
        ][..];
        let first = read_frame(&mut pipe, Vec::new()).expect("read the first frame");
        assert_eq!((first.width, first.height), (2, 1));
        assert_eq!(first.pixels, [1, 2, 3, 255, 4, 5, 6, 255]);
        let second = read_frame(&mut pipe, first.pixels).expect("read the second frame");
        assert_eq!((second.width, second.height), (1, 1));
        assert_eq!(second.pixels, [7, 8, 9, 255]);
        assert!(pipe.is_empty());
    }

    #[test]
    fn rejects_frame_sizes_outside_the_surface_budget() {
        for mut header in [&[0, 0, 1, 0][..], &[1, 5, 1, 0], &[209, 2, 209, 2]] {
            let result = read_frame(&mut header, Vec::new());
            assert_eq!(
                result.err().map(|error| error.kind()),
                Some(io::ErrorKind::InvalidData)
            );
        }
    }
}
