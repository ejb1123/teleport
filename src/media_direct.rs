//! Windows: the direct FFmpeg decoder scheduled without GStreamer. Received
//! access units wait in a queue (`AppSrc`, named for the appsrc it replaces)
//! that a decoding thread (`Pipeline`) drains, so the receive loop, its
//! backlog limits and its recovery work as on Linux and macOS.
use super::{
    LatestImage,
    ffmpeg_media::{self, State},
};
use anyhow::{Context, Result};
use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

#[derive(Default)]
struct Queue {
    /// Access units in arrival order: bytes, receive-ledger key, queued at.
    frames: VecDeque<(bytes::Bytes, u64, Instant)>,
    bytes: u64,
    /// Bumped by every reset, so a unit taken before it is not decoded after.
    generation: u64,
    closed: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
    /// Held while a unit decodes, and by a reset for its whole duration.
    decoding: Mutex<()>,
    state: Arc<State>,
    /// Why the decoding thread stopped, if it did.
    error: Mutex<Option<String>>,
}

/// The decoder's input queue. Cloning shares it.
#[derive(Clone)]
pub struct AppSrc(Arc<Shared>);

impl AppSrc {
    pub fn decoder_backend(&self) -> String {
        self.0.state.decoder_backend()
    }

    pub fn current_level_buffers(&self) -> u64 {
        self.0.queue.lock().unwrap().frames.len() as u64
    }

    pub fn current_level_bytes(&self) -> u64 {
        self.0.queue.lock().unwrap().bytes
    }

    /// How long the oldest queued access unit has waited.
    pub fn queued_time(&self) -> Duration {
        self.0
            .queue
            .lock()
            .unwrap()
            .frames
            .front()
            .map_or(Duration::ZERO, |(_, _, at)| at.elapsed())
    }

    pub fn push(&self, bytes: bytes::Bytes, key: u64) -> Result<()> {
        let mut queue = self.0.queue.lock().unwrap();
        anyhow::ensure!(!queue.closed, "video decoder stopped");
        queue.bytes += bytes.len() as u64;
        queue.frames.push_back((bytes, key, Instant::now()));
        drop(queue);
        self.0.ready.notify_one();
        Ok(())
    }

    /// Drop every queued unit and the decoder's references; with
    /// `replacement`, decode in software from now on. Waits for a unit being
    /// decoded to finish.
    pub fn reset(
        &self,
        stats: &crate::stats::StreamStats,
        replacement: Option<&'static str>,
    ) -> Result<()> {
        let _decoding = self.0.decoding.lock().unwrap();
        {
            let mut queue = self.0.queue.lock().unwrap();
            queue.frames.clear();
            queue.bytes = 0;
            queue.generation += 1;
        }
        self.0.state.flush();
        if replacement.is_some() {
            *stats.decoder.lock().unwrap() = self.0.state.software_decoder()?;
        }
        stats.reset_pending();
        Ok(())
    }
}

/// The decoding thread; dropping it stops the thread.
pub struct Pipeline {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Pipeline {
    pub fn download_gpu_frames(&self) -> Result<()> {
        self.shared.state.download_gpu_frames();
        Ok(())
    }

    pub fn error(&self) -> Result<()> {
        match self.shared.error.lock().unwrap().as_ref() {
            Some(error) => anyhow::bail!("video decoder stopped: {error}"),
            None => Ok(()),
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.shared.queue.lock().unwrap().closed = true;
        self.shared.ready.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) fn decoder(
    state: Arc<State>,
    stats: Arc<crate::stats::StreamStats>,
) -> Result<(Pipeline, AppSrc, LatestImage)> {
    let shared = Arc::new(Shared {
        queue: Mutex::default(),
        ready: Condvar::new(),
        decoding: Mutex::new(()),
        state,
        error: Mutex::new(None),
    });
    let image: LatestImage = Arc::new(Mutex::new(None));
    let thread = {
        let (shared, latest) = (shared.clone(), image.clone());
        std::thread::Builder::new()
            .name("video-decoder".into())
            .spawn(move || decode(&shared, &stats, &latest))
            .context("start the video decoder thread")?
    };
    Ok((
        Pipeline {
            shared: shared.clone(),
            thread: Some(thread),
        },
        AppSrc(shared),
        image,
    ))
}

fn decode(shared: &Shared, stats: &crate::stats::StreamStats, latest: &LatestImage) {
    loop {
        let (bytes, key, generation) = {
            let mut queue = shared.queue.lock().unwrap();
            loop {
                if queue.closed {
                    return;
                }
                if let Some((bytes, key, _)) = queue.frames.pop_front() {
                    queue.bytes -= bytes.len() as u64;
                    break (bytes, key, queue.generation);
                }
                queue = shared.ready.wait(queue).unwrap();
            }
        };
        let _decoding = shared.decoding.lock().unwrap();
        // A reset between taking this unit and decoding it dropped its GOP.
        if shared.queue.lock().unwrap().generation != generation {
            continue;
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ffmpeg_media::decode_unit(&shared.state, stats, latest, &bytes, key, false)
        }));
        match result {
            Ok(Ok(())) => (),
            Ok(Err(error)) => ffmpeg_media::decode_failed(stats, &error),
            Err(_) => {
                *shared.error.lock().unwrap() = Some("the decoder panicked".into());
                shared.queue.lock().unwrap().closed = true;
                super::wake_presenter();
                return;
            }
        }
    }
}

/// `teleport doctor` on Windows: FFmpeg's embedded software probe, then
/// each hardware decoder on this machine's GPU, then audio.
pub fn doctor() -> Result<()> {
    anyhow::ensure!(
        crate::ffmpeg::enabled()?,
        "TELEPORT_VIDEO_BACKEND=gstreamer is not available on Windows; unset it"
    );
    println!("Video codec backend: direct FFmpeg (no GStreamer on Windows)");
    let mut report = Vec::new();
    ffmpeg_media::doctor_codecs(&mut report)?;
    for line in report {
        println!("{line}");
    }
    crate::audio::doctor()
}
