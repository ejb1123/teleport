//! Native AVFoundation capture. VideoToolbox is only reported after an IDR
//! actually arrives. Keep raw images in GStreamer and copy only encoded AUs.
use crate::{direct_host::Output, media::Pipeline, protocol};
use anyhow::{Context, Result, ensure};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app::AppSink;
use std::time::{Duration, Instant};

mod input;
pub use input::{Controls, clipboard_read, clipboard_write};

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGPreflightPostEventAccess() -> bool;
}

/// What macOS lets this process do now (Privacy & Security).
#[cfg(target_os = "macos")]
pub fn permissions() -> crate::daemon::Permissions {
    // SAFETY: These CoreGraphics permission checks take no pointers.
    unsafe {
        crate::daemon::Permissions {
            screen_recording: CGPreflightScreenCaptureAccess(),
            control: CGPreflightPostEventAccess(),
        }
    }
}

/// Tell the agent that started this host what macOS lets it do, for the
/// app. `ask`: under the sharing service, ask macOS for screen recording
/// when it is not allowed yet: macOS then lists Teleport in Privacy &
/// Security (and asks once), so the app's "Allow screen recording" finds
/// it there.
#[cfg(target_os = "macos")]
pub fn report_permissions(ask: bool) {
    let mut now = permissions();
    if ask && !now.screen_recording && crate::daemon::under_agent() {
        // SAFETY: as above.
        now.screen_recording = unsafe { CGRequestScreenCaptureAccess() };
    }
    crate::daemon::signal_permissions(now);
}

/// Why capture cannot start: macOS does not allow screen recording. Under
/// the sharing service the fix is in the app on the Mac; a host started by
/// hand is started again after the change.
#[cfg(target_os = "macos")]
fn screen_recording_refused() -> String {
    if crate::daemon::under_agent() {
        "This Mac does not let Teleport record its screen yet. On the Mac, open Teleport → Settings → This Mac and click Allow screen recording.".into()
    } else {
        "This Mac does not let Teleport record its screen. Allow Teleport in System Settings → Privacy & Security → Screen & System Audio Recording, then start the host again.".into()
    }
}

pub struct Capture {
    pipeline: Pipeline,
    hardware: bool,
    worker: Option<std::thread::JoinHandle<Result<()>>>,
}

impl Capture {
    pub fn hardware(&self) -> bool {
        self.hardware
    }
    pub fn error(&self) -> Result<()> {
        self.pipeline.error()?;
        ensure!(
            !self
                .worker
                .as_ref()
                .is_some_and(|worker| worker.is_finished()),
            "screen capture stopped"
        );
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.pipeline.0.set_state(gst::State::Null);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn pipeline(fps: u32, bitrate: u32, hardware: bool) -> Result<(Pipeline, AppSink, gst::Sample)> {
    #[cfg(target_os = "macos")]
    let source = "avfvideosrc capture-screen=true capture-screen-cursor=true";
    // Only built into the Linux unit test binary. Exercise the real encoder,
    // parser, transport, authentication and client without a desktop session.
    #[cfg(all(test, target_os = "linux"))]
    let source = "videotestsrc is-live=true ! video/x-raw,width=320,height=180 ! identity";
    let encoder = if hardware {
        format!(
            "video/x-raw,format=NV12 ! vtenc_h264_hw realtime=true allow-frame-reordering=false bitrate={bitrate} max-keyframe-interval={fps}"
        )
    } else {
        format!(
            "videoconvert ! video/x-raw,format=I420 ! x264enc tune=zerolatency speed-preset=ultrafast bframes=0 bitrate={bitrate} key-int-max={fps}"
        )
    };
    let description = format!(
        "{source} ! video/x-raw,framerate={fps}/1 ! queue max-size-buffers=2 max-size-time=0 max-size-bytes=0 leaky=downstream ! {encoder} ! h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=encoded max-buffers=2 sync=false drop=false"
    );
    let pipeline = Pipeline(
        gst::parse::launch(&description)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("not a capture pipeline"))?,
    );
    let sink = pipeline
        .0
        .by_name("encoded")
        .context("missing encoded sink")?
        .downcast::<AppSink>()
        .map_err(|_| anyhow::anyhow!("expected appsink"))?;
    pipeline.0.set_state(gst::State::Playing)?;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        pipeline.error()?;
        if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) {
            let buffer = sample.buffer().context("missing capture buffer")?;
            if !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT)
                && protocol::keyframe(
                    protocol::VideoCodec::H264,
                    buffer.map_readable()?.as_slice(),
                )
            {
                return Ok((pipeline, sink, sample));
            }
        }
    }
    anyhow::bail!("no encoded keyframe from screen capture")
}

fn publish(output: &mut Output, sample: gst::Sample) -> Result<()> {
    let caps = sample
        .caps()
        .and_then(|caps| caps.structure(0))
        .context("missing H.264 caps")?;
    let width = caps.get::<i32>("width")?.try_into()?;
    let height = caps.get::<i32>("height")?.try_into()?;
    let buffer = sample.buffer().context("missing capture buffer")?;
    let key = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
    output.write(
        width,
        height,
        key,
        bytes::Bytes::copy_from_slice(buffer.map_readable()?.as_slice()),
    )
}

pub fn start(fps: u32, bitrate: u32, mut output: Output) -> Result<Capture> {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: These CoreGraphics permission APIs take no pointers. start
        // is called after checking the viewer credential.
        let allowed = unsafe { CGPreflightScreenCaptureAccess() || CGRequestScreenCaptureAccess() };
        if !allowed {
            // The app shows it, with the button that opens the setting.
            report_permissions(false);
            // Typed, so the viewer is told how to fix it (direct_host).
            return Err(anyhow::anyhow!(screen_recording_refused())
                .context(protocol::Refusal::HostPermission));
        }
    }
    let (hardware, (pipeline, sink, sample)) = match pipeline(fps, bitrate, true) {
        Ok(stream) => (true, stream),
        Err(error) => {
            tracing::warn!(%error,"hardware screen capture failed, trying software H.264");
            (false, pipeline(fps, bitrate, false)?)
        }
    };
    publish(&mut output, sample)?;
    let worker = std::thread::Builder::new()
        .name("screen-h264".into())
        .spawn(move || {
            while let Ok(sample) = sink.pull_sample() {
                if let Err(error) = publish(&mut output, sample) {
                    tracing::error!(%error,"cannot publish screen frame");
                    return Err(error);
                }
            }
            Ok(())
        })?;
    Ok(Capture {
        pipeline,
        hardware,
        worker: Some(worker),
    })
}
