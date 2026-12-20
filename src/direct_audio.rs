//! Optional playback capture for direct hosts. Only the authenticated
//! viewer's session owns these resources. There is no microphone fallback.
pub use backend::start;

#[cfg(windows)]
mod backend {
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
        time::Duration,
    };

    unsafe extern "C" {
        fn tp_win_loopback_open(handle: *mut *mut c_void) -> i32;
        fn tp_win_loopback_read(
            handle: *mut c_void,
            data: *mut u8,
            capacity: i32,
            length: *mut i32,
        ) -> i32;
        fn tp_win_loopback_close(handle: *mut c_void);
    }

    struct Loopback(NonNull<c_void>);

    impl Drop for Loopback {
        fn drop(&mut self) {
            // SAFETY: this thread owns the single successful COM open.
            unsafe { tp_win_loopback_close(self.0.as_ptr()) };
        }
    }

    impl Loopback {
        fn open() -> Result<Self> {
            let mut ptr = std::ptr::null_mut();
            // SAFETY: the C adapter fills the handle only on success.
            let result = unsafe { tp_win_loopback_open(&mut ptr) };
            ensure!(
                result >= 0,
                "cannot start WASAPI output capture (HRESULT {result:#010x})"
            );
            Ok(Self(NonNull::new(ptr).context("missing WASAPI handle")?))
        }

        fn packet<'a>(&mut self, packet: &'a mut [u8; 4096]) -> Result<&'a [u8]> {
            let mut length = 0;
            // SAFETY: the worker owns this handle and passes the full
            // writable capacity. The C code retains neither output pointer.
            let result = unsafe {
                tp_win_loopback_read(
                    self.0.as_ptr(),
                    packet.as_mut_ptr(),
                    packet.len() as i32,
                    &mut length,
                )
            };
            ensure!(
                result >= 0,
                "WASAPI capture failed (HRESULT {result:#010x})"
            );
            packet
                .get(..usize::try_from(length)?)
                .context("invalid Opus packet length")
        }
    }

    pub struct Capture {
        stop: Arc<AtomicBool>,
        worker: Option<JoinHandle<Result<()>>>,
    }

    impl Capture {
        pub fn error(&mut self) -> Result<()> {
            if self
                .worker
                .as_ref()
                .is_some_and(|worker| worker.is_finished())
            {
                self.worker
                    .take()
                    .unwrap()
                    .join()
                    .map_err(|_| anyhow::anyhow!("desktop audio worker panicked"))??;
                anyhow::bail!("desktop audio worker stopped");
            }
            Ok(())
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(worker) = self.worker.take() {
                worker.thread().unpark();
                let _ = worker.join();
            }
        }
    }

    pub fn start(mut track: moq_net::track::Producer) -> Result<Capture> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let (started, ready) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("wasapi-loopback".into())
            .spawn(move || {
                let mut audio = match Loopback::open() {
                    Ok(audio) => audio,
                    Err(error) => {
                        let _ = started.send(Err(error));
                        return Ok(());
                    }
                };
                if started.send(Ok(())).is_err() {
                    return Ok(());
                }
                let mut data = [0; 4096];
                while !stopping.load(Ordering::Acquire) {
                    let packet = audio.packet(&mut data)?;
                    if packet.is_empty() {
                        // The shared mixer may be idle for an entire session.
                        thread::park_timeout(Duration::from_millis(3));
                        continue;
                    }
                    let mut group = track.append_group()?;
                    group.write_frame(
                        moq_net::Timestamp::now(),
                        bytes::Bytes::copy_from_slice(packet),
                    )?;
                    group.finish()?;
                }
                Ok(())
            })?;
        let capture = Capture {
            stop,
            worker: Some(worker),
        };
        ready.recv().context("WASAPI initialization stopped")??;
        Ok(capture)
    }

    #[cfg(test)]
    #[test]
    #[ignore = "requires a Windows output device playing audio"]
    fn wasapi_captures_playback() -> Result<()> {
        let mut src = Loopback::open()?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut data = [0; 4096];
        while src.packet(&mut data)?.is_empty() {
            ensure!(
                std::time::Instant::now() < deadline,
                "no system playback within five seconds"
            );
            thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod backend {
    use crate::media::Pipeline;
    use anyhow::{Context, Result};
    use gstreamer::{self as gst, prelude::*};

    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        fn tp_mac_loopback_open(
            source: *mut std::ffi::c_void,
            error: *mut i32,
        ) -> *mut std::ffi::c_void;
        fn tp_mac_loopback_close(handle: *mut std::ffi::c_void);
    }

    pub struct Capture {
        #[cfg(target_os = "macos")]
        handle: std::ptr::NonNull<std::ffi::c_void>,
        pipeline: Pipeline,
    }

    #[cfg(target_os = "macos")]
    // SAFETY: the handle owns an ARC-retained observer. ScreenCaptureKit
    // uses a serial callback queue. Stopping it has no thread affinity.
    unsafe impl Send for Capture {}

    impl Capture {
        pub fn error(&mut self) -> Result<()> {
            self.pipeline.error()
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for Capture {
        fn drop(&mut self) {
            // SAFETY: close consumes our single retained observer. The
            // observer retains its own appsrc reference for late callbacks.
            unsafe { tp_mac_loopback_close(self.handle.as_ptr()) };
        }
    }

    pub fn start(track: moq_net::track::Producer) -> Result<Capture> {
        #[cfg(target_os = "macos")]
        let source = "appsrc name=system_audio caps=audio/x-raw,format=F32LE,channels=2,rate=48000,layout=interleaved is-live=true format=time do-timestamp=true block=false max-buffers=4 leaky-type=downstream";
        #[cfg(all(test, target_os = "linux"))]
        let source = "audiotestsrc is-live=true wave=sine volume=0.05 samplesperbuffer=480";
        let description = format!(
            "{source} ! audio/x-raw,format=F32LE,channels=2,rate=48000,layout=interleaved ! audioconvert ! opusenc bitrate=128000 frame-size=10 audio-type=restricted-lowdelay ! appsink name=encoded_audio sync=false max-buffers=4 drop=false"
        );
        let pipeline = Pipeline(
            gst::parse::launch(&description)?
                .downcast::<gst::Pipeline>()
                .map_err(|_| anyhow::anyhow!("invalid desktop audio pipeline"))?,
        );
        let sink = pipeline
            .0
            .by_name("encoded_audio")
            .context("missing Opus sink")?
            .downcast::<gstreamer_app::AppSink>()
            .map_err(|_| anyhow::anyhow!("expected audio appsink"))?;
        crate::audio::publish_packets(&sink, track, None);
        pipeline.0.set_state(gst::State::Playing)?;
        #[cfg(target_os = "macos")]
        let handle = {
            let source = pipeline
                .0
                .by_name("system_audio")
                .context("missing system audio input")?;
            let mut error = 0;
            // SAFETY: the pipeline owns this live GstAppSrc throughout the
            // call. The adapter retains a reference until the observer dies.
            std::ptr::NonNull::new(unsafe { tp_mac_loopback_open(source.as_ptr().cast(), &mut error) })
                .with_context(|| format!("cannot capture macOS system audio ({error}); requires macOS 13+ and Screen & System Audio Recording permission"))?
        };
        Ok(Capture {
            #[cfg(target_os = "macos")]
            handle,
            pipeline,
        })
    }
}
