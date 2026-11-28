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

// The libmpv helper writes fixed-size, tightly packed BGRA frames to stdout.
const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;
const FRAME_BYTES: usize = (WIDTH * HEIGHT * 4) as usize;

pub(crate) struct SurfaceFrames {
    ready: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<Vec<u8>>>>,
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
                if pipe.read_exact(&mut marker).is_err() || marker != [b'R'] {
                    return;
                }
                signal.store(true, Ordering::Release);
                let mut buffer = vec![0; FRAME_BYTES];
                while pipe.read_exact(&mut buffer).is_ok() {
                    let Ok(mut output) = output.lock() else { break };
                    // Keep one unread frame. If GPUI falls behind, drop the older frame.
                    buffer = output
                        .replace(buffer)
                        .unwrap_or_else(|| vec![0; FRAME_BYTES]);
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
        let image = RgbaImage::from_raw(WIDTH, HEIGHT, frame)?;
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
