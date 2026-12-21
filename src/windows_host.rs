//! Primary display capture for a single Windows session.
//! No capture resources survive the session. All GDI calls, including cleanup,
//! are on the same dedicated thread and there is no queue of raw frames.
#[path = "windows_controls.rs"]
mod controls;
pub use controls::{Controls, clipboard_read, clipboard_write};

use crate::{
    direct_host::Output,
    ffmpeg::{self, Codec, Config},
    protocol::{self, VideoCodec},
};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::c_void,
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

unsafe extern "C" {
    fn tp_win_display_size(width: *mut i32, height: *mut i32);
    fn tp_win_capture_open(width: i32, height: i32) -> *mut c_void;
    fn tp_win_capture_read(capture: *mut c_void, dst: *mut u8, len: usize) -> i32;
    fn tp_win_capture_close(capture: *mut c_void);
}

struct Desktop {
    handle: NonNull<c_void>,
    width: u32,
    height: u32,
    nv12: Vec<u8>,
}

impl Desktop {
    fn open() -> Result<Self> {
        let (mut w, mut h) = (0, 0);
        // SAFETY: valid out pointers. No handle leaves this thread.
        unsafe { tp_win_display_size(&mut w, &mut h) };
        let (width, height) = (u32::try_from(w)? & !1, u32::try_from(h)? & !1);
        protocol::validate_video_size(width, height)?;
        // SAFETY: size is even and bounded above. Drop closes the returned handle.
        let handle = NonNull::new(unsafe { tp_win_capture_open(width as i32, height as i32) })
            .context("cannot capture the primary Windows display")?;
        Ok(Self {
            handle,
            width,
            height,
            nv12: vec![0; (width * height * 3 / 2) as usize],
        })
    }

    fn read(&mut self) -> Result<()> {
        // SAFETY: the C adapter checks the destination size against the
        // dimensions stored in this live capture handle.
        let ok = unsafe {
            tp_win_capture_read(
                self.handle.as_ptr(),
                self.nv12.as_mut_ptr(),
                self.nv12.len(),
            )
        };
        ensure!(ok != 0, "display changed or desktop capture stopped");
        Ok(())
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        // SAFETY: unique handle returned by tp_win_capture_open on this thread.
        unsafe { tp_win_capture_close(self.handle.as_ptr()) };
    }
}

struct Encoder(Codec);

impl Encoder {
    fn open(screen: &Desktop, fps: u32, bitrate: u32, name: &str) -> Result<(Self, bytes::Bytes)> {
        let mut encoder = Self(Codec::new(Config {
            encoder: true,
            name: name.into(),
            codec: VideoCodec::H264,
            width: screen.width,
            height: screen.height,
            fps,
            kbps: bitrate,
            gop: fps,
            preset: Default::default(),
            gpu_input: false,
            hdr: false,
            ten_bit: false,
            chroma444: false,
            intra_refresh: 0,
            output: 1,
        })?);
        let (key, packet) = encoder.encode(screen, 0)?;
        ensure!(key, "encoder did not produce an initial Annex B IDR");
        Ok((encoder, packet))
    }

    fn encode(&mut self, screen: &Desktop, sequence: u64) -> Result<(bool, bytes::Bytes)> {
        self.0.submit_frame(&screen.nv12, sequence, sequence == 0)?;
        let frame = self.0.receive()?.context("low latency encoder stalled")?;
        let key = frame.key && protocol::keyframe(VideoCodec::H264, &frame.bytes);
        Ok((key, frame.bytes.into()))
    }
}

pub struct Capture {
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    status: mpsc::Receiver<Result<bool>>,
    hardware: bool,
}

impl Capture {
    pub fn hardware(&self) -> bool {
        self.hardware
    }

    pub fn error(&self) -> Result<()> {
        match self.status.try_recv() {
            Ok(result) => result.map(|_| ()),
            Err(mpsc::TryRecvError::Empty) => Ok(()),
            Err(mpsc::TryRecvError::Disconnected) => anyhow::bail!("Windows capture stopped"),
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

pub fn start(fps: u32, bitrate: u32, mut output: Output) -> Result<Capture> {
    spawn(fps, bitrate, move |w, h, key, data| {
        output.write(w, h, key, data)
    })
}

fn spawn(
    fps: u32,
    bitrate: u32,
    mut publish: impl FnMut(u32, u32, bool, bytes::Bytes) -> Result<()> + Send + 'static,
) -> Result<Capture> {
    ensure!(
        (1..=protocol::MAX_FPS).contains(&fps),
        "invalid capture rate"
    );
    let stopped = Arc::new(AtomicBool::new(false));
    let done = stopped.clone();
    let (tx, status) = mpsc::channel();
    let worker = thread::Builder::new()
        .name("windows-capture".into())
        .spawn(move || {
            let mut run = || -> Result<()> {
                let mut screen = Desktop::open()?;
                screen.read()?;
                let (mut encoder, first) =
                    ffmpeg::probing(|| Encoder::open(&screen, fps, bitrate, "h264_nvenc"))
                        .or_else(|error| {
                            tracing::info!(%error, "NVENC unavailable, using software H.264");
                            Encoder::open(&screen, fps, bitrate, "libx264")
                        })?;
                let hardware = encoder.0.config.name == "h264_nvenc";
                if done.load(Ordering::Acquire) {
                    return Ok(());
                }
                publish(screen.width, screen.height, true, first)?;
                tx.send(Ok(hardware)).context("capture startup cancelled")?;
                let period = Duration::from_secs_f64(1.0 / f64::from(fps));
                let mut deadline = Instant::now();
                for sequence in 1.. {
                    deadline += period;
                    while !done.load(Ordering::Acquire) && Instant::now() < deadline {
                        thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
                    }
                    if done.load(Ordering::Acquire) {
                        break;
                    }
                    // Slow capture/encoding must never result in a burst of stale frames.
                    deadline = deadline.max(Instant::now());
                    screen.read()?;
                    let (key, packet) = encoder.encode(&screen, sequence)?;
                    if done.load(Ordering::Acquire) {
                        break;
                    }
                    publish(screen.width, screen.height, key, packet)?;
                }
                Ok(())
            };
            if let Err(error) = run() {
                let _ = tx.send(Err(error));
            }
        })?;
    let hardware = match status.recv_timeout(Duration::from_secs(8)) {
        Ok(result) => result?,
        Err(error) => {
            // A hung driver must not block startup indefinitely. The worker
            // checks this flag before publishing and owns all its resources.
            stopped.store(true, Ordering::Release);
            worker.thread().unpark();
            return Err(error).context("Windows capture failed to start");
        }
    };
    Ok(Capture {
        stopped,
        worker: Some(worker),
        status,
        hardware,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "captures the primary display; use an isolated test desktop"]
    fn capture_encode_decode_and_stop() -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let capture = spawn(10, 8000, move |w, h, key, data| {
            tx.send((w, h, key, data))?;
            Ok(())
        })?;
        let mut decoder = Codec::new(Config {
            encoder: false,
            name: "software".into(),
            output: 1,
            codec: VideoCodec::H264,
            width: 0,
            height: 0,
            fps: 10,
            kbps: 8000,
            gop: 0,
            preset: Default::default(),
            gpu_input: false,
            hdr: false,
            ten_bit: false,
            chroma444: false,
            intra_refresh: 0,
        })?;
        for i in 0..12 {
            let (w, h, key, packet) = rx.recv_timeout(Duration::from_secs(3))?;
            if i == 0 || i == 10 {
                assert!(key);
            }
            decoder.submit(&packet, i)?;
            let frame = decoder.receive()?.context("missing decoded display")?;
            assert_eq!((frame.width, frame.height), (w, h));
            assert_eq!(frame.bytes.len(), (w * h * 3 / 2) as usize);
            capture.error()?;
        }
        drop(capture);
        while rx.try_recv().is_ok() {}
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        Ok(())
    }
}
