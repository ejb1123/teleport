//! Direct FFmpeg video codecs. GStreamer is only the capture/appsrc scheduler;
//! no GStreamer encoder, decoder, parser or gst-libav element is used here.
use super::*;
use crate::ffmpeg::{Codec, Config};
use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;

/// Reopen-and-continue budget for encoder errors; reset by any encoded frame.
#[cfg(target_os = "linux")]
const MAX_CONSECUTIVE_ENCODE_FAILURES: u32 = 3;

pub(super) struct State {
    codec: Mutex<Codec>,
    /// Set by a client keyframe request; consumed by the next encoded frame.
    #[cfg(target_os = "linux")]
    keyframe: std::sync::atomic::AtomicBool,
    /// Encoders: force an IDR after this many frames without one. Starts at the
    /// historical fps/4 so every client recovers by itself; lengthened once
    /// the client declares it requests keyframes on loss.
    #[cfg(target_os = "linux")]
    key_interval: std::sync::atomic::AtomicU32,
    /// Encoders: put a `protocol::FrameTiming` header in front of every
    /// frame (the client declared `ClientFeatures::frame_timing`).
    #[cfg(target_os = "linux")]
    frame_timing: std::sync::atomic::AtomicBool,
    #[cfg(target_os = "linux")]
    pub metrics: Option<Arc<EncoderMetrics>>,
    #[cfg(target_os = "linux")]
    reopen: Reopen,
}

/// Bitrate changes the open encoder cannot apply in place (VA-API, QSV,
/// x265): a replacement is opened on its own thread while the current encoder
/// keeps producing frames, then swapped in before the next frame.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct Reopen {
    replacement: Mutex<Option<Codec>>,
    /// Bitrate requested last; 0 = the open encoder's own.
    target_kbps: std::sync::atomic::AtomicU32,
    /// Set by `set_bitrate`; consumed by the encoding thread.
    pending: std::sync::atomic::AtomicBool,
    running: std::sync::atomic::AtomicBool,
    /// Why the last background reopen failed; reported by the next change.
    error: Mutex<Option<String>>,
}

#[cfg(not(windows))]
pub(super) fn state(pipeline: &gst::Pipeline) -> Option<Arc<State>> {
    // Private, immutable qdata slot owns exactly Arc<State>; the pipeline
    // reference keeps that slot alive throughout cloning. No one steals it.
    unsafe {
        pipeline
            .data::<Arc<State>>("teleport-direct-ffmpeg")
            .map(|pointer| pointer.as_ref().clone())
    }
}
#[cfg(not(windows))]
fn attach(pipeline: &gst::Pipeline, state: Arc<State>) {
    unsafe {
        pipeline.set_data("teleport-direct-ffmpeg", state);
    }
}
impl State {
    pub fn flush(&self) {
        self.codec.lock().unwrap().flush();
    }
    pub fn decoder_backend(&self) -> String {
        self.codec.lock().unwrap().config.name.clone()
    }
    pub fn download_gpu_frames(&self) {
        use_cpu_output(&mut self.codec.lock().unwrap().config);
    }
    pub fn software_decoder(&self) -> Result<String> {
        let mut codec = self.codec.lock().unwrap();
        ensure!(!codec.config.encoder, "not a decoder");
        let mut config = codec.config.clone();
        // A software decoder cannot supply hardware surfaces.
        use_cpu_output(&mut config);
        config.name = "software".into();
        *codec = Codec::new(config)?;
        Ok(decoder_label(&codec.config))
    }
    #[cfg(target_os = "linux")]
    pub fn request_keyframe(&self) {
        self.keyframe.store(true, Ordering::Relaxed);
    }
    #[cfg(target_os = "linux")]
    pub fn set_key_interval(&self, frames: u32) {
        // The client asks for an IDR when it needs one; an encoder refreshing
        // intra blocks heals losses by itself, so it needs no periodic IDRs.
        let frames = if self.intra_refresh() {
            u32::MAX
        } else {
            frames
        };
        self.key_interval.store(frames.max(1), Ordering::Relaxed);
    }
    #[cfg(target_os = "linux")]
    pub fn set_frame_timing(&self) {
        self.frame_timing.store(true, Ordering::Relaxed);
    }
    /// The encoder heals losses by periodic intra refresh.
    #[cfg(target_os = "linux")]
    pub fn intra_refresh(&self) -> bool {
        self.codec.lock().unwrap().config.intra_refresh > 0
    }
    #[cfg(target_os = "linux")]
    pub fn bitrate(&self) -> u32 {
        match self.reopen.target_kbps.load(Ordering::Acquire) {
            0 => self.codec.lock().unwrap().config.kbps,
            target => target,
        }
    }
    /// Only encoders with in-place updates (tp_codec_set_bitrate).
    /// A reopen would add another keyframe to the startup burst.
    #[cfg(target_os = "linux")]
    pub(super) fn try_opening_rate(&self, kbps: u32) -> bool {
        let live = {
            let codec = self.codec.lock().unwrap();
            let name = &codec.config.name;
            name == "libx264" || name.ends_with("_nvenc")
        };
        live && self.set_bitrate(kbps).is_ok()
    }
    /// Never waits for the encoder: the change is applied by the encoding
    /// thread before its next frame (whose encode may hold the codec for a
    /// whole frame time), and a reopen happens on a thread of its own.
    #[cfg(target_os = "linux")]
    pub fn set_bitrate(&self, kbps: u32) -> Result<()> {
        ensure!((1..=100_000).contains(&kbps), "invalid video bitrate");
        ensure!(self.metrics.is_some(), "not an encoder");
        if let Some(error) = self.reopen.error.lock().unwrap().take() {
            anyhow::bail!("encoder could not change bitrate: {error}");
        }
        self.reopen.target_kbps.store(kbps, Ordering::Release);
        self.reopen.pending.store(true, Ordering::Release);
        Ok(())
    }
    /// Encoding thread, before each frame: swap in a reopened encoder, then
    /// apply a requested bitrate change.
    #[cfg(target_os = "linux")]
    fn apply_bitrate(self: &Arc<Self>, codec: &mut Codec) -> bool {
        let mut replaced = false;
        if let Some(replacement) = self.reopen.replacement.lock().unwrap().take() {
            *codec = replacement;
            replaced = true;
        }
        if !self.reopen.pending.swap(false, Ordering::AcqRel) {
            return replaced;
        }
        let kbps = self.reopen.target_kbps.load(Ordering::Acquire);
        if codec.config.kbps == kbps {
            return replaced;
        }
        // NVENC and libx264 reconfigure in place at the next frame: no new
        // hardware session, no forced IDR during the congestion that caused
        // this change. (Verified by the in-place bitrate codec test.)
        match codec.set_bitrate_in_place(kbps) {
            Ok(true) => return replaced,
            Ok(false) => (),
            Err(error) => {
                *self.reopen.error.lock().unwrap() = Some(format!("{error:#}"));
                self.reopen.target_kbps.store(0, Ordering::Release);
                return replaced;
            }
        }
        // FFmpeg does not provide a universal mutable bitrate contract. Reopen
        // (a new IDR/GOP) instead of claiming a change merely because
        // AVCodecContext.bit_rate accepted an assignment, but beside the
        // encoder, which keeps producing frames: opening a VA-API or x265
        // encoder takes tens to hundreds of ms.
        if !self.reopen.running.swap(true, Ordering::AcqRel) {
            let (state, config) = (self.clone(), codec.config.clone());
            if let Err(error) = std::thread::Builder::new()
                .name("encoder-reopen".into())
                .spawn(move || state.reopen(config))
            {
                *self.reopen.error.lock().unwrap() = Some(error.to_string());
                self.reopen.target_kbps.store(0, Ordering::Release);
                self.reopen.running.store(false, Ordering::Release);
            }
        }
        replaced
    }
    #[cfg(target_os = "linux")]
    fn reopen(&self, config: Config) {
        loop {
            let kbps = self.reopen.target_kbps.load(Ordering::Acquire);
            match Codec::new(Config {
                kbps,
                ..config.clone()
            }) {
                Ok(codec) => *self.reopen.replacement.lock().unwrap() = Some(codec),
                Err(error) => {
                    tracing::warn!(%error, kbps, "encoder reopen for a bitrate change failed; keeping the current encoder");
                    *self.reopen.error.lock().unwrap() = Some(format!("{error:#}"));
                    self.reopen.target_kbps.store(0, Ordering::Release);
                    self.reopen.running.store(false, Ordering::Release);
                    return;
                }
            }
            self.reopen.running.store(false, Ordering::Release);
            // A change made while this one opened found `running` set and
            // left it here.
            let target = self.reopen.target_kbps.load(Ordering::Acquire);
            if target == kbps || target == 0 || self.reopen.running.swap(true, Ordering::AcqRel) {
                return;
            }
        }
    }
}

/// Match the embedded probe packets. VideoToolbox on M1 Pro rejected the
/// 64x48 H.264 4:2:0 fixture. NVDEC also needs larger HEVC and AV1 frames.
/// Only the separate H.264 4:4:4 fixture still uses the original dimensions.
fn probe_size(format: VideoFormat) -> (u32, u32) {
    if format.codec == VideoCodec::H264 && format.chroma444 {
        (64, 48)
    } else {
        (160, 160)
    }
}

fn config(name: &str, format: VideoFormat, output: i32) -> Config {
    let (width, height) = probe_size(format);
    Config {
        encoder: false,
        name: name.into(),
        codec: format.codec,
        hdr: format.hdr(),
        chroma444: format.chroma444,
        ten_bit: format.ten_bit,
        width,
        height,
        fps: 30,
        kbps: 1000,
        output,
        gop: 0,
        gpu_input: false,
        preset: Default::default(),
        intra_refresh: 0,
    }
}

/// The software encoder for `codec`.
fn software_encoder(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "libx264",
        VideoCodec::H265 => "libx265",
        VideoCodec::Av1 => "libsvtav1",
    }
}

// A decoder-only install may have no encoders at all. Keep three real
// packets per format, each preceded by a big-endian u16 length. The same
// neutral frames and settings are used by the optional encoder self-test.
fn probe_packets(format: VideoFormat) -> Result<[&'static [u8]; 3]> {
    format.validate()?;
    let mut data: &[u8] = match (format.codec, format.hdr(), format.chroma444, format.ten_bit) {
        (VideoCodec::H264, false, false, false) => include_bytes!("ffmpeg/probes/h264.bin"),
        (VideoCodec::H264, false, true, false) => include_bytes!("ffmpeg/probes/h264-444.bin"),
        (VideoCodec::H265, false, false, false) => include_bytes!("ffmpeg/probes/h265.bin"),
        (VideoCodec::H265, false, true, false) => include_bytes!("ffmpeg/probes/h265-444.bin"),
        (VideoCodec::H265, false, false, true) => include_bytes!("ffmpeg/probes/h265-10.bin"),
        (VideoCodec::H265, true, false, false) => include_bytes!("ffmpeg/probes/h265-hdr.bin"),
        (VideoCodec::Av1, false, false, false) => include_bytes!("ffmpeg/probes/av1.bin"),
        (VideoCodec::Av1, false, false, true) => include_bytes!("ffmpeg/probes/av1-10.bin"),
        _ => anyhow::bail!("no decoder probe for {format:?}"),
    };
    let mut packets = [&[][..]; 3];
    for packet in &mut packets {
        let (length, rest) = data
            .split_first_chunk()
            .context("missing probe packet length")?;
        (*packet, data) = rest
            .split_at_checked(usize::from(u16::from_be_bytes(*length)))
            .context("truncated probe packet")?;
    }
    ensure!(data.is_empty(), "unexpected trailing decoder probe data");
    Ok(packets)
}

#[cfg(test)]
fn fixture_formats() -> impl Iterator<Item = VideoFormat> {
    VideoCodec::ALL.into_iter().flat_map(|codec| {
        let base = VideoFormat::from(codec);
        [
            base,
            VideoFormat {
                chroma444: true,
                ..base
            },
            VideoFormat {
                ten_bit: true,
                ..base
            },
            VideoFormat {
                dynamic_range: DynamicRange::Hdr10,
                ..base
            },
        ]
        .into_iter()
        .filter(|format| format.validate().is_ok())
    })
}

#[cfg(test)]
#[test]
fn embedded_probe_streams_decode_all_supported_formats() -> Result<()> {
    for format in fixture_formats() {
        let packets = probe_packets(format)?;
        probe_decoder("software", format, &packets, output_format(format, true))
            .with_context(|| format!("failed to decode embedded {format:?} probe"))?;
    }
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "regenerate decoder probe streams in TELEPORT_WRITE_PROBES"]
fn regenerate_decoder_probes() -> Result<()> {
    let Some(dir) = std::env::var_os("TELEPORT_WRITE_PROBES") else {
        return Ok(());
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir)?;
    for format in fixture_formats() {
        let suffix = if format.hdr() {
            "-hdr"
        } else if format.ten_bit {
            "-10"
        } else if format.chroma444 {
            "-444"
        } else {
            ""
        };
        let packets = synthetic(format)?;
        ensure!(packets.len() == 3, "expected three probe packets");
        let mut data = Vec::new();
        for packet in packets {
            data.extend(u16::try_from(packet.len())?.to_be_bytes());
            data.extend(packet);
        }
        std::fs::write(
            dir.join(format!("{}{suffix}.bin", format.codec.track())),
            data,
        )?;
    }
    Ok(())
}

fn synthetic(format: VideoFormat) -> Result<Vec<Vec<u8>>> {
    let mut config = config(software_encoder(format.codec), format, 1);
    config.encoder = true;
    let mut encoder = Codec::new(config.clone())?;
    let raw = neutral_frame(
        config.width,
        config.height,
        format.depth10(),
        format.chroma444,
    );
    let mut packets = Vec::new();
    for pts in 0..3 {
        encoder.submit(&raw, pts)?;
        while let Some(packet) = encoder.receive()? {
            if packets.is_empty() {
                ensure!(packet.key, "probe must begin with a keyframe");
            }
            packets.push(packet.bytes);
        }
    }
    ensure!(
        !packets.is_empty(),
        "FFmpeg synthetic encoder produced no packets"
    );
    Ok(packets)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    #[tokio::test]
    #[ignore = "requires GStreamer capture plugins; codecs are direct FFmpeg"]
    async fn session_key_interval_defaults_short_and_lengthens_on_request() -> Result<()> {
        gst::init()?;
        let mut broadcast = moq_net::broadcast::Info::new().produce();
        let track = broadcast.create_track(VideoCodec::H264.track(), None)?;
        let mut subscriber = track.subscribe(None);
        let encode = encoder(
            "videotestsrc is-live=true pattern=ball",
            (320, 180),
            30,
            2000,
            track,
            EncoderKind::Software,
            VideoCodec::H264.into(),
        )?;
        // Count groups (each starts at an IDR) arriving within a window.
        async fn groups_within(
            subscriber: &mut moq_net::track::Subscriber,
            window: Duration,
        ) -> Result<u32> {
            let deadline = tokio::time::Instant::now() + window;
            let mut groups = 0;
            while let Ok(group) = tokio::time::timeout_at(deadline, subscriber.recv_group()).await {
                group?.context("track closed")?;
                groups += 1;
            }
            Ok(groups)
        }
        // Clients that never declare keyframe requests keep fps/4 (4 IDR/s).
        let legacy = groups_within(&mut subscriber, Duration::from_millis(1500)).await?;
        ensure!(
            legacy >= 4,
            "legacy cadence produced only {legacy} groups in 1.5 s"
        );
        encode.set_key_interval(30 * 4);
        let _ = groups_within(&mut subscriber, Duration::from_millis(300)).await?;
        let long = groups_within(&mut subscriber, Duration::from_millis(1500)).await?;
        ensure!(
            long <= 1,
            "long interval still produced {long} groups in 1.5 s"
        );
        encode.request_keyframe()?;
        ensure!(
            groups_within(&mut subscriber, Duration::from_millis(500)).await? >= 1,
            "requested keyframe did not start a group"
        );
        Ok(())
    }

    /// The browser client spike (web/spike/risk4.py): write two seconds of
    /// the H.264 access units a session carries, exactly as published, to
    /// $TELEPORT_DUMP_H264. Each record is a key flag byte (1 = the frame
    /// starts a group, an IDR), a big-endian u32 length and the frame.
    #[tokio::test]
    #[ignore = "writes a file for web/spike; requires GStreamer capture plugins"]
    async fn dump_h264_access_units_for_the_browser_spike() -> Result<()> {
        let Some(path) = std::env::var_os("TELEPORT_DUMP_H264") else {
            return Ok(());
        };
        gst::init()?;
        let mut broadcast = moq_net::broadcast::Info::new().produce();
        let track = broadcast.create_track(VideoCodec::H264.track(), None)?;
        let mut subscriber = track.subscribe(None);
        let _encode = encoder(
            "videotestsrc is-live=true pattern=ball",
            (320, 180),
            30,
            2000,
            track,
            EncoderKind::Software,
            VideoCodec::H264.into(),
        )?;
        let mut out = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while let Ok(group) = tokio::time::timeout_at(deadline, subscriber.recv_group()).await {
            let mut group = group?.context("track closed")?;
            let mut first = true;
            while let Ok(Ok(Some(frame))) =
                tokio::time::timeout_at(deadline, group.read_frame()).await
            {
                out.push(u8::from(first));
                out.extend_from_slice(&(frame.payload.len() as u32).to_be_bytes());
                out.extend_from_slice(&frame.payload);
                first = false;
            }
        }
        ensure!(!out.is_empty(), "no access units");
        std::fs::write(path, out)?;
        Ok(())
    }

    /// G9: a still screen gets one refinement burst after it settles, a
    /// moving one none; high bitrates and Intel encoders are left alone.
    #[tokio::test]
    #[ignore = "requires GStreamer capture plugins; codecs are direct FFmpeg"]
    async fn still_screen_is_refined_once_at_low_bitrate() -> Result<()> {
        gst::init()?;
        // 640x360 at 30 FPS and 250 kbit/s: 0.036 bits per pixel.
        let run = |pattern: &str| -> Result<u64> {
            let before = REFINED.load(Ordering::Relaxed);
            let encode = encoder(
                &format!("videotestsrc is-live=true pattern={pattern}"),
                (640, 360),
                30,
                250,
                moq_net::broadcast::Info::new()
                    .produce()
                    .create_track(VideoCodec::H264.track(), None)?,
                EncoderKind::Software,
                VideoCodec::H264.into(),
            )?;
            std::thread::sleep(Duration::from_millis(1200));
            encode.error()?;
            drop(encode);
            Ok(REFINED.load(Ordering::Relaxed) - before)
        };
        let moving = run("ball")?;
        // (smpte has a noise patch, so it never stands still.)
        let still = run("colors")?;
        eprintln!("refinement frames: moving {moving}, still {still}");
        ensure!(moving == 0, "a moving screen was refined");
        ensure!(
            (1..=u64::from(REFINE_FRAMES)).contains(&still),
            "a still screen got {still} refinement frames"
        );
        let config = |name: &str, kbps| Config {
            encoder: true,
            name: name.into(),
            width: 2560,
            height: 1440,
            fps: 60,
            kbps,
            ..config("", VideoCodec::H264.into(), 1)
        };
        let due = |config: &Config| {
            let mut refiner = Refiner::new();
            refiner.changed_at -= REFINE_AFTER;
            refiner.due(true, config)
        };
        assert!(due(&config("h264_nvenc", 5000)));
        assert!(!due(&config("h264_nvenc", 20_000)));
        assert!(!due(&config("h264_vaapi", 5000)));
        let mut refiner = Refiner::new();
        refiner.changed_at -= REFINE_AFTER;
        assert!(refiner.due(true, &config("libx264", 5000)));
        assert!(
            !refiner.due(true, &config("libx264", 5000)),
            "refined twice"
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires GStreamer capture plugins; codecs are direct FFmpeg"]
    async fn direct_pipeline_bitrate_reopen_reset_and_generation() -> Result<()> {
        gst::init()?;
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            let mut broadcast = moq_net::broadcast::Info::new().produce();
            let track = broadcast.create_track(codec.track(), None)?;
            let mut subscriber = track.subscribe(None);
            let encode = encoder(
                "videotestsrc is-live=true",
                (320, 180),
                30,
                20_000,
                track,
                EncoderKind::Software,
                codec.into(),
            )?;
            ensure!(
                encode.0.by_name("video_encoder").is_none(),
                "unexpected GStreamer encoder"
            );
            let stats = Arc::new(crate::stats::StreamStats::default());
            let (decode, input, image) =
                decoder(true, stats.clone(), codec.into(), true, false, None)?;
            ensure!(
                decode.0.by_name("video_decoder").is_none(),
                "unexpected GStreamer decoder"
            );
            for (round, bitrate) in [20_000, 40_000].into_iter().enumerate() {
                if round != 0 {
                    encode.set_video_bitrate(bitrate)?;
                    super::super::reset_decoder(&input, stats.clone()).await?;
                    *image.lock().unwrap() = None;
                }
                ensure!(encode.video_bitrate()? == bitrate);
                let mut group =
                    tokio::time::timeout(Duration::from_secs(3), subscriber.recv_group())
                        .await??
                        .context("no group")?;
                let packet = tokio::time::timeout(
                    Duration::from_secs(3),
                    crate::protocol::read_frame(&mut group, crate::protocol::MAX_FRAME),
                )
                .await??
                .context("no keyframe")?;
                let generation = round as u64 + 10;
                let key = stats.received(packet.len(), generation);
                let mut buffer = gst::Buffer::from_slice(packet);
                stamp_video_buffer(buffer.get_mut().unwrap(), key);
                input.push_buffer(buffer)?;
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    if let Some(frame) = image.lock().unwrap().take() {
                        ensure!(frame.video_group == Some(generation));
                        ensure!((frame.width, frame.height) == (320, 180));
                        ensure!(frame.nv12.is_some());
                        break;
                    }
                    ensure!(Instant::now() < deadline, "direct decode did not recover");
                    decode.error()?;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            ensure!(encode.encoder_metrics()?.encoder.starts_with("ffmpeg:"));
            encode.error()?;
            decode.error()?;
        }
        Ok(())
    }

    /// Called with every new capture pipeline before it starts (tests feed
    /// their `appsrc` from here).
    pub(super) static PIPELINE_HOOK: Mutex<Option<PipelineHook>> = Mutex::new(None);
    type PipelineHook = Box<dyn Fn(&gst::Pipeline) + Send>;
    /// Frames the test capture has pushed (to compare with frames encoded).
    static PUSHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    unsafe extern "C" {
        fn gst_dmabuf_allocator_new() -> *mut gst::ffi::GstAllocator;
        fn gst_dmabuf_allocator_alloc(
            allocator: *mut gst::ffi::GstAllocator,
            fd: std::ffi::c_int,
            size: usize,
        ) -> *mut gst::ffi::GstMemory;
    }

    const COLORS: [[u8; 3]; 4] = [[200, 40, 40], [40, 180, 60], [50, 60, 210], [230, 230, 230]];

    /// A live test capture: DMA-BUFs exported by a GPU (like a compositor's
    /// screencast buffers), or the same quadrants in CPU memory (like a
    /// PipeWire SHM buffer). Content is static; each frame is a new buffer
    /// referencing it, so the source itself costs (almost) nothing.
    enum TestCapture {
        Dmabuf(Arc<crate::ffmpeg::TestDmabuf>),
        Cpu(bytes::Bytes),
    }

    impl TestCapture {
        fn new(dmabuf: bool, node: Option<&str>, size: (u32, u32)) -> Result<Option<Self>> {
            if dmabuf {
                return Ok(
                    crate::ffmpeg::TestDmabuf::new(node, size.0, size.1, COLORS)?
                        .map(|source| Self::Dmabuf(Arc::new(source))),
                );
            }
            let (width, height) = (size.0 as usize, size.1 as usize);
            let mut rgba = vec![255_u8; width * height * 4];
            for y in 0..height {
                for x in 0..width {
                    let color = COLORS[(y >= height / 2) as usize * 2 + (x >= width / 2) as usize];
                    rgba[(y * width + x) * 4..][..3].copy_from_slice(&color);
                }
            }
            Ok(Some(Self::Cpu(rgba.into())))
        }

        fn description(&self, size: (u32, u32), fps: u32) -> Result<String> {
            let caps = match self {
                Self::Dmabuf(source) => format!(
                    "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format={}",
                    gstreamer_video::dma_drm_fourcc_to_string(
                        source.frame.fourcc,
                        source.frame.modifier
                    )
                ),
                Self::Cpu(_) => "video/x-raw,format=RGBA".into(),
            };
            Ok(format!(
                "appsrc name=test_capture is-live=true do-timestamp=true format=time max-buffers=2 block=false caps=\"{caps},width={},height={},framerate={fps}/1\"",
                size.0, size.1
            ))
        }

        /// Push a frame every 1/fps (paced to absolute deadlines, so the
        /// rate holds at 180 FPS) from a thread until the pipeline stops.
        /// `TELEPORT_BENCH_JITTER_US` delays each frame by a random 0..=N µs,
        /// like a compositor's vblank-to-delivery scheduling.
        fn feed(&self, pipeline: &gst::Pipeline, fps: u32) {
            let Some(source) = pipeline.by_name("test_capture") else {
                return;
            };
            let source = source.downcast::<gstreamer_app::AppSrc>().unwrap();
            let capture = match self {
                Self::Dmabuf(source) => Self::Dmabuf(source.clone()),
                Self::Cpu(bytes) => Self::Cpu(bytes.clone()),
            };
            let motion = crate::capture::TEST_GPU_SOURCE
                .lock()
                .unwrap()
                .as_ref()
                .map(|source| source.size);
            let jitter: u64 = std::env::var("TELEPORT_BENCH_JITTER_US")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            std::thread::spawn(move || {
                let allocator = unsafe { gst_dmabuf_allocator_new() };
                let period = Duration::from_secs(1) / fps;
                let mut vblank = Instant::now();
                let mut random = 0x9e37_79b9_7f4a_7c15_u64;
                loop {
                    let buffer = match &capture {
                        Self::Cpu(bytes) => gst::Buffer::from_slice(bytes.clone()),
                        Self::Dmabuf(dmabuf) => {
                            let frame = dmabuf.frame;
                            let size = unsafe { libc::lseek(frame.fds[0], 0, libc::SEEK_END) };
                            let memory = unsafe {
                                gst_dmabuf_allocator_alloc(
                                    allocator,
                                    libc::dup(frame.fds[0]),
                                    size as usize,
                                )
                            };
                            let mut buffer = gst::Buffer::new();
                            let writable = buffer.get_mut().unwrap();
                            writable.append_memory(unsafe {
                                gst::glib::translate::from_glib_full(memory)
                            });
                            gstreamer_video::VideoMeta::add_full(
                                writable,
                                gstreamer_video::VideoFrameFlags::empty(),
                                gstreamer_video::VideoFormat::DmaDrm,
                                frame.width as u32,
                                frame.height as u32,
                                &[frame.offsets[0] as usize],
                                &[frame.pitches[0] as i32],
                            )
                            .unwrap();
                            if let Some((width, height)) = motion {
                                // Pan a native-sized crop over the larger texture. Both
                                // quadrant boundaries move without CPU pixel uploads.
                                let n = PUSHED.load(Ordering::Relaxed) as u32;
                                let x = (n * 4 % 512).abs_diff(256);
                                let y = (n * 2 % 256).abs_diff(128);
                                gstreamer_video::VideoCropMeta::add(
                                    writable,
                                    (x, y, width, height),
                                );
                            }
                            buffer
                        }
                    };
                    if source.push_buffer(buffer).is_err() {
                        break;
                    }
                    PUSHED.fetch_add(1, Ordering::Relaxed);
                    vblank += period;
                    random ^= random << 13;
                    random ^= random >> 7;
                    random ^= random << 17;
                    let delay = Duration::from_micros(random % (jitter + 1));
                    std::thread::sleep((vblank + delay).saturating_duration_since(Instant::now()));
                }
                unsafe { gst::ffi::gst_object_unref(allocator.cast()) };
            });
        }
    }

    /// Show the encoder's own logs (path, fallback) with `RUST_LOG`.
    fn test_tracing() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_test_writer()
            .try_init();
    }

    fn process_cpu() -> Duration {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
        let time = |t: libc::timeval| {
            Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
        };
        time(usage.ru_utime) + time(usage.ru_stime)
    }

    /// Run `encoder()` on a test capture for `seconds` after a warm-up and
    /// return (encoder label, frames encoded, host CPU ms/frame, capture→packet
    /// ms, submit→packet ms, frames captured, last decoded frame).
    #[allow(clippy::type_complexity)]
    fn run_capture(
        kind: EncoderKind,
        capture: TestCapture,
        size: (u32, u32),
        fps: u32,
        seconds: f64,
    ) -> Result<(String, u64, f64, f64, f64, u64, crate::ffmpeg::Frame)> {
        let description = capture.description(size, fps)?;
        let capture = Arc::new(capture);
        let feeder = capture.clone();
        *PIPELINE_HOOK.lock().unwrap() = Some(Box::new(move |pipeline: &gst::Pipeline| {
            feeder.feed(pipeline, fps)
        }));
        // `TELEPORT_BENCH_CODEC=h265` / `TELEPORT_BENCH_CHROMA444=1`: other
        // formats than 4:2:0 H.264.
        let format = VideoFormat {
            codec: match std::env::var("TELEPORT_BENCH_CODEC").as_deref() {
                Ok("h265") => VideoCodec::H265,
                Ok("av1") => VideoCodec::Av1,
                _ => VideoCodec::H264,
            },
            chroma444: std::env::var("TELEPORT_BENCH_CHROMA444").as_deref() == Ok("1"),
            ..Default::default()
        };
        let mut broadcast = moq_net::broadcast::Info::new().produce();
        let track = broadcast.create_track(format.codec.track(), None)?;
        let mut subscriber = track.subscribe(None);
        let encode = encoder(
            &description,
            size,
            fps,
            crate::protocol::auto_bitrate(size.0, size.1, fps),
            track,
            kind,
            format,
        );
        *PIPELINE_HOOK.lock().unwrap() = None;
        let encode = encode?;
        let metrics = encode.encoder_metrics()?;
        std::thread::sleep(Duration::from_millis(500));
        let (before, cpu_before, pushed_before) = (
            *metrics.totals.lock().unwrap(),
            process_cpu(),
            PUSHED.load(Ordering::Relaxed),
        );
        std::thread::sleep(Duration::from_secs_f64(seconds));
        let (after, cpu_after, pushed_after) = (
            *metrics.totals.lock().unwrap(),
            process_cpu(),
            PUSHED.load(Ordering::Relaxed),
        );
        encode.error()?;
        let label = metrics.encoder.clone();
        let frames = after.2 - before.2;
        ensure!(frames > 0, "{label}: no frames encoded");
        let per_frame = |sum: u64| sum as f64 / frames as f64 / 1000.0;
        // Decode what is being sent: the newest complete group.
        let mut packets = Vec::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
        runtime.block_on(async {
            while tokio::time::Instant::now() < deadline
                && let Ok(Ok(Some(mut group))) =
                    tokio::time::timeout_at(deadline, subscriber.recv_group()).await
            {
                let mut frames = Vec::new();
                // Pending packets can complete immediately even past a Tokio
                // timeout. Bound reads inside a continuously active GOP too.
                while tokio::time::Instant::now() < deadline
                    && let Ok(Ok(Some(packet))) = tokio::time::timeout_at(
                        deadline.min(tokio::time::Instant::now() + Duration::from_millis(50)),
                        crate::protocol::read_frame(&mut group, crate::protocol::MAX_FRAME),
                    )
                    .await
                {
                    frames.push(packet.to_vec());
                }
                if !frames.is_empty() {
                    packets = frames;
                }
            }
        });
        drop(encode);
        let mut decoder = Codec::new(Config {
            width: size.0,
            height: size.1,
            ..config("software", format, 0)
        })?;
        let mut last = None;
        for (index, packet) in packets.iter().enumerate() {
            decoder.submit(packet, index as u64)?;
            while let Some(frame) = decoder.receive()? {
                last = Some(frame);
            }
        }
        Ok((
            label,
            frames,
            (cpu_after - cpu_before).as_secs_f64() * 1000.0 / frames as f64,
            per_frame(after.3 - before.3),
            per_frame(after.1 - before.1),
            pushed_after - pushed_before,
            last.context("nothing decoded")?,
        ))
    }

    fn check_colors(frame: &crate::ffmpeg::Frame, label: &str) -> Result<()> {
        let (width, height) = (frame.width as usize, frame.height as usize);
        for (quadrant, (x, y)) in [
            (width / 4, height / 4),
            (width * 3 / 4, height / 4),
            (width / 4, height * 3 / 4),
            (width * 3 / 4, height * 3 / 4),
        ]
        .into_iter()
        .enumerate()
        {
            let actual = &frame.bytes[(y * width + x) * 3..][..3];
            for channel in 0..3 {
                ensure!(
                    (COLORS[quadrant][channel] as i32 - actual[channel] as i32).abs() <= 8,
                    "{label}: pixel ({x},{y}) {actual:?}, source {:?}",
                    COLORS[quadrant]
                );
            }
        }
        Ok(())
    }

    /// Feed the VA encoder from its own EGL device, including hybrid systems
    /// where renderD128 supports display but cannot encode the requested codec.
    fn vaapi_test_node() -> Option<String> {
        let codec = match std::env::var("TELEPORT_BENCH_CODEC").as_deref() {
            Ok("h265") => VideoCodec::H265,
            Ok("av1") => VideoCodec::Av1,
            _ => VideoCodec::H264,
        };
        let name = hardware_encoder(EncoderKind::Vaapi, codec.into())?;
        Some(name.split_once('@')?.1.to_owned())
    }
    fn zero_copy_targets() -> Vec<(EncoderKind, Option<String>)> {
        let mut targets = vec![(EncoderKind::Nvidia, None)];
        if let Some(node) = vaapi_test_node() {
            targets.push((EncoderKind::Vaapi, Some(node)));
        }
        targets
    }

    /// DMA-BUF capture through the real encoder pipeline on each GPU: the
    /// decoded stream shows the captured colours, the active path is
    /// reported, and a source that cannot negotiate DMA-BUFs falls back to
    /// CPU capture (logged, still streaming).
    #[test]
    #[ignore = "requires NVENC or VA-API and an EGL device exporting DMA-BUFs"]
    fn zero_copy_capture_pipeline_and_fallback() -> Result<()> {
        if std::env::var("TELEPORT_TEST_HARDWARE").as_deref() != Ok("1") {
            eprintln!("SKIP: set TELEPORT_TEST_HARDWARE=1 on a machine with NVENC or VA-API");
            return Ok(());
        }
        test_tracing();
        gst::init()?;
        ZERO_COPY_FAILED.store(false, Ordering::Relaxed);
        let size = (1280, 720);
        let mut passed = 0;
        for (kind, node) in zero_copy_targets() {
            let Some(capture) = TestCapture::new(true, node.as_deref(), size)? else {
                eprintln!("SKIP {kind:?}: no EGL device exporting DMA-BUFs");
                continue;
            };
            let (label, frames, ..) = match run_capture(kind, capture, size, 60, 1.0) {
                Ok(result) => result,
                Err(error) if ZERO_COPY_FAILED.load(Ordering::Relaxed) => {
                    return Err(error.context(format!("{kind:?} zero-copy capture failed")));
                }
                Err(error) => {
                    eprintln!("SKIP {kind:?}: {error:#}");
                    continue;
                }
            };
            ensure!(
                label.ends_with(" DMA-BUF zero-copy"),
                "{kind:?} did not use zero-copy: {label}"
            );
            let (.., decoded) = run_capture(
                kind,
                TestCapture::new(true, node.as_deref(), size)?.context("source vanished")?,
                size,
                60,
                0.3,
            )?;
            check_colors(&decoded, &label)?;
            ensure!(!ZERO_COPY_FAILED.load(Ordering::Relaxed));
            eprintln!("PASS {label}: {frames} frames");
            passed += 1;
        }
        ensure!(passed > 0, "no zero-copy encoder available");
        // A "DMA-BUF" source that only produces CPU memory: negotiation
        // fails, the encoder falls back to CPU capture and keeps streaming.
        let kind = zero_copy_targets()
            .into_iter()
            .map(|(kind, _)| kind)
            .find(|kind| {
                let capture = TestCapture::new(false, None, size).unwrap().unwrap();
                run_capture(*kind, capture, size, 60, 0.2).is_ok()
            })
            .context("no encoder for the fallback check")?;
        let pipeline = encoder(
            "videotestsrc is-live=true ! identity name=memory:DMABuf",
            size,
            30,
            4000,
            moq_net::broadcast::Info::new()
                .produce()
                .create_track(VideoCodec::H264.track(), None)?,
            kind,
            VideoCodec::H264.into(),
        )?;
        let metrics = pipeline.encoder_metrics()?;
        ensure!(
            !metrics.encoder.contains("zero-copy"),
            "{}",
            metrics.encoder
        );
        ensure!(
            ZERO_COPY_FAILED.load(Ordering::Relaxed),
            "fallback not recorded"
        );
        std::thread::sleep(Duration::from_millis(500));
        pipeline.error()?;
        ensure!(
            metrics.totals.lock().unwrap().2 > 0,
            "fallback encoded nothing"
        );
        ZERO_COPY_FAILED.store(false, Ordering::Relaxed);
        eprintln!("PASS fallback to CPU capture on {kind:?}");
        Ok(())
    }

    /// The real desktop through the xdg-desktop-portal: whatever the
    /// compositor negotiates (DMA-BUF unless `TELEPORT_CAPTURE_ZERO_COPY=0`).
    /// Opens its own portal session (no restore token, no input).
    #[tokio::test]
    #[ignore = "opens a desktop portal session; set TELEPORT_TEST_PORTAL=1"]
    async fn portal_capture_benchmark() -> Result<()> {
        if std::env::var("TELEPORT_TEST_PORTAL").as_deref() != Ok("1") {
            eprintln!("SKIP: set TELEPORT_TEST_PORTAL=1 inside a graphical session");
            return Ok(());
        }
        test_tracing();
        gst::init()?;
        let kind = match std::env::var("TELEPORT_TEST_ENCODER").as_deref() {
            Ok("vaapi") => EncoderKind::Vaapi,
            _ => EncoderKind::Nvidia,
        };
        let fps = std::env::var("TELEPORT_BENCH_FPS")
            .ok()
            .and_then(|fps| fps.parse().ok())
            .unwrap_or(60);
        let mut capture =
            crate::capture::Capture::open_with_options("portal", None, 0, false).await?;
        let size = (capture.width & !1, capture.height & !1);
        // Count what PipeWire delivers before the rate limit, and keep the
        // source to report the format the compositor negotiated.
        let source = Arc::new(Mutex::new(None::<gst::Element>));
        let found = source.clone();
        *PIPELINE_HOOK.lock().unwrap() = Some(Box::new(move |pipeline: &gst::Pipeline| {
            let Some(element) = pipeline
                .iterate_elements()
                .into_iter()
                .flatten()
                .find(|element| {
                    element
                        .factory()
                        .is_some_and(|factory| factory.name() == "pipewiresrc")
                })
            else {
                return;
            };
            element
                .static_pad("src")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, |_, _| {
                    PUSHED.fetch_add(1, Ordering::Relaxed);
                    gst::PadProbeReturn::Ok
                });
            *found.lock().unwrap() = Some(element);
        }));
        let encode = encoder(
            &capture.pipeline_source(),
            size,
            fps,
            // TELEPORT_BENCH_KBPS: e.g. 5000 to see refinement (G9).
            std::env::var("TELEPORT_BENCH_KBPS")
                .ok()
                .and_then(|kbps| kbps.parse().ok())
                .unwrap_or_else(|| crate::protocol::auto_bitrate(size.0, size.1, fps)),
            moq_net::broadcast::Info::new()
                .produce()
                .create_track(VideoCodec::H264.track(), None)?,
            kind,
            VideoCodec::H264.into(),
        )?;
        *PIPELINE_HOOK.lock().unwrap() = None;
        let refined = REFINED.load(Ordering::Relaxed);
        let metrics = encode.encoder_metrics()?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Some(caps) = source
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|source| source.static_pad("src")?.current_caps())
        {
            eprintln!("PipeWire negotiated {caps}");
        }
        let (before, cpu_before, delivered_before) = (
            *metrics.totals.lock().unwrap(),
            process_cpu(),
            PUSHED.load(Ordering::Relaxed),
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
        let (after, cpu_after, delivered_after) = (
            *metrics.totals.lock().unwrap(),
            process_cpu(),
            PUSHED.load(Ordering::Relaxed),
        );
        encode.error()?;
        let frames = after.2 - before.2;
        ensure!(frames > 0, "no frames captured");
        let per_frame = |sum: u64| sum as f64 / frames as f64 / 1000.0;
        eprintln!(
            "BENCH portal {} {}x{} at {fps}: {} delivered, {frames} frames encoded, CPU {:.2} ms/frame, capture->packet {:.2} ms, submit->packet {:.2} ms",
            metrics.encoder,
            size.0,
            size.1,
            delivered_after - delivered_before,
            (cpu_after - cpu_before).as_secs_f64() * 1000.0 / frames as f64,
            per_frame(after.3 - before.3),
            per_frame(after.1 - before.1),
        );
        eprintln!(
            "REFINED {} frames (still-screen refinement)",
            REFINED.load(Ordering::Relaxed) - refined
        );
        drop(encode);
        capture.close().await;
        Ok(())
    }

    /// The portal's cursor metadata mode (G11): negotiates on this
    /// compositor, rides on the captured (DMA-BUF unless
    /// `TELEPORT_CAPTURE_ZERO_COPY=0`) buffers and reaches the cursor hub.
    /// Opens its own portal session (no restore token, no input); a shape
    /// arrives only while the pointer is on the captured monitor.
    #[tokio::test]
    #[ignore = "opens a desktop portal session; set TELEPORT_TEST_PORTAL=1"]
    async fn portal_cursor_metadata() -> Result<()> {
        if std::env::var("TELEPORT_TEST_PORTAL").as_deref() != Ok("1") {
            eprintln!("SKIP: set TELEPORT_TEST_PORTAL=1 inside a graphical session");
            return Ok(());
        }
        test_tracing();
        gst::init()?;
        let mut capture =
            crate::capture::Capture::open_with_options("portal", None, 0, true).await?;
        ensure!(
            capture.cursor_metadata(),
            "the compositor did not offer cursor metadata"
        );
        let mut feed = crate::pw_cursor::subscribe();
        let mut seen = false;
        // The pointer is on one monitor; only that stream carries its shape.
        for monitor in 0..capture.monitors.len() {
            capture.select_monitor(monitor).await?;
            let size = (capture.width & !1, capture.height & !1);
            let (metas, stale) = (
                crate::pw_cursor::METAS.load(Ordering::Relaxed),
                crate::pw_cursor::STALE.load(Ordering::Relaxed),
            );
            let encode = encoder(
                &capture.pipeline_source(),
                size,
                60,
                crate::protocol::auto_bitrate(size.0, size.1, 60),
                moq_net::broadcast::Info::new()
                    .produce()
                    .create_track(VideoCodec::H264.track(), None)?,
                EncoderKind::Nvidia,
                VideoCodec::H264.into(),
            )?;
            let metrics = encode.encoder_metrics()?;
            tokio::time::sleep(Duration::from_secs(2)).await;
            encode.error()?;
            let metas = crate::pw_cursor::METAS.load(Ordering::Relaxed) - metas;
            seen |= metas > 0;
            eprintln!(
                "CURSOR monitor {monitor} {}x{} {}: {metas} buffers with cursor meta, {} stale (cursor-only) dropped, {} frames encoded, shape {:?}, position {:?}",
                size.0,
                size.1,
                metrics.encoder,
                crate::pw_cursor::STALE.load(Ordering::Relaxed) - stale,
                metrics.totals.lock().unwrap().2,
                feed.shapes.borrow_and_update().clone(),
                *feed.positions.borrow_and_update(),
            );
            drop(encode);
        }
        ensure!(seen, "no cursor meta on the captured buffers");
        capture.close().await;
        Ok(())
    }

    /// Host cost per frame, CPU capture vs DMA-BUF zero-copy, at 1080p and
    /// 4K on each GPU (60 FPS live test source; whole-process CPU time, so
    /// it includes driver threads).
    #[test]
    #[ignore = "benchmark; requires NVENC or VA-API and an EGL device exporting DMA-BUFs"]
    fn zero_copy_capture_benchmark() -> Result<()> {
        if std::env::var("TELEPORT_TEST_HARDWARE").as_deref() != Ok("1") {
            eprintln!("SKIP: set TELEPORT_TEST_HARDWARE=1 on a machine with NVENC or VA-API");
            return Ok(());
        }
        test_tracing();
        gst::init()?;
        ZERO_COPY_FAILED.store(false, Ordering::Relaxed);
        let seconds = std::env::var("TELEPORT_BENCH_SECONDS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(4.0);
        for (kind, node) in zero_copy_targets() {
            for size in [(1920, 1080), (3840, 2160)] {
                for dmabuf in [false, true] {
                    let Some(capture) = TestCapture::new(dmabuf, node.as_deref(), size)? else {
                        eprintln!("SKIP {kind:?}: no EGL device exporting DMA-BUFs");
                        continue;
                    };
                    match run_capture(kind, capture, size, 60, seconds) {
                        Ok((label, frames, cpu, capture, encode, _, decoded)) => {
                            check_colors(&decoded, &label)?;
                            eprintln!(
                                "BENCH {label} {}x{}: {frames} frames, CPU {cpu:.2} ms/frame, capture->packet {capture:.2} ms, submit->packet {encode:.2} ms",
                                size.0, size.1
                            );
                        }
                        Err(error) => {
                            eprintln!("SKIP {kind:?} {size:?} dmabuf={dmabuf}: {error:#}")
                        }
                    }
                }
            }
        }
        ensure!(
            !ZERO_COPY_FAILED.load(Ordering::Relaxed),
            "zero-copy fell back"
        );
        Ok(())
    }

    /// Run alone. A GPU test source feeds a normal host, local QUIC connection
    /// and a separate SDL client. Presentation stops at swap, before scanout.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires an offscreen NVIDIA GL context and a built client"]
    async fn gpu_loopback_latency() -> Result<()> {
        if std::env::var("TELEPORT_TEST_HARDWARE").as_deref() != Ok("1") {
            eprintln!(
                "SKIPPED gpu_loopback_latency: set TELEPORT_TEST_HARDWARE=1 with NVIDIA GL and NVENC"
            );
            return Ok(());
        }
        use clap::Parser;
        let binary = std::env::var("TELEPORT_TEST_BINARY")
            .context("set TELEPORT_TEST_BINARY to a built client")?;
        let size = std::env::var("TELEPORT_BENCH_SIZE").unwrap_or_else(|_| "1920x1080".into());
        let (width, height) = size.split_once('x').context("expected WIDTHxHEIGHT")?;
        let size = (width.parse()?, height.parse()?);
        crate::protocol::validate_video_size(size.0, size.1)?;
        let fps = std::env::var("TELEPORT_BENCH_FPS").unwrap_or_else(|_| "240".into());
        let rate: u32 = fps.parse()?;
        ensure!((1..=240).contains(&rate));
        let frames = (rate * 6).to_string();
        gst::init()?;
        test_tracing();
        crate::protocol::clock_us(Instant::now());
        let texture = (size.0 + 256, size.1 + 128);
        let capture =
            TestCapture::new(true, None, texture)?.context("no NVIDIA DMA-BUF capture")?;
        struct ResetCapture;
        impl Drop for ResetCapture {
            fn drop(&mut self) {
                PIPELINE_HOOK.lock().unwrap().take();
                crate::capture::TEST_GPU_SOURCE.lock().unwrap().take();
            }
        }
        let _reset = ResetCapture;
        ZERO_COPY_FAILED.store(false, Ordering::Relaxed);
        PUSHED.store(0, Ordering::Relaxed);
        *crate::capture::TEST_GPU_SOURCE.lock().unwrap() = Some(crate::capture::TestGpuSource {
            pipeline: capture.description(texture, rate)?,
            size,
        });
        *PIPELINE_HOOK.lock().unwrap() =
            Some(Box::new(move |pipeline| capture.feed(pipeline, rate)));
        let temp = tempfile::tempdir()?;
        let pairing = temp.path().join("pair.json");
        let address = std::net::UdpSocket::bind("127.0.0.1:0")?
            .local_addr()?
            .to_string();
        let cli = crate::Cli::try_parse_from([
            "teleport",
            "host",
            "--source",
            "test",
            "--width",
            "0",
            "--fps",
            &fps,
            "--encoder",
            "nvidia",
            "--listen",
            &address,
            "--pairing-file",
            pairing.to_str().unwrap(),
        ])?;
        let Some(crate::Command::Host(options)) = cli.command else {
            unreachable!()
        };
        let client = async {
            while !pairing.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let output = tokio::process::Command::new(binary)
                .args([
                    "client",
                    &address,
                    "--codec",
                    "h264",
                    "--exit-after-frames",
                    &frames,
                    "--pairing-file",
                ])
                .arg(&pairing)
                .env("SDL_VIDEODRIVER", "offscreen")
                .env("TELEPORT_BENCH_SIZE", format!("{}x{}", size.0, size.1))
                .env("NO_COLOR", "1")
                .env("RUST_LOG", "teleport=info")
                .kill_on_drop(true)
                .output()
                .await?;
            let log = String::from_utf8_lossy(&output.stdout);
            eprintln!("{log}");
            ensure!(
                output.status.success(),
                "client failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let field = |key: &str| -> Result<u64> {
                let value = log
                    .split_once(key)
                    .context("missing client timing field")?
                    .1;
                Ok(value
                    .split_whitespace()
                    .next()
                    .context("missing field value")?
                    .parse()?)
            };
            ensure!(
                field("gpu_presented=")? == u64::from(rate * 6),
                "GPU presentation fell back"
            );
            ensure!(
                log.contains(&format!(
                    "GPU video viewport width={} height={}",
                    size.0, size.1
                )),
                "unexpected presentation size"
            );
            let interval = field("frame_time_mean_us=")?;
            let presented = 1_000_000.0 / interval as f64;
            let timings = log
                .split_once(" total_us=\"")
                .context("missing latency summary")?
                .1;
            let (median, tail) = timings
                .split_once('"')
                .context("missing latency values")?
                .0
                .split_once('/')
                .context("missing p95")?;
            let p95: u64 = tail.parse()?;
            ensure!(interval > 0 && p95 > 0);
            eprintln!(
                "LOOPBACK {}x{} at {rate}: {presented:.1} presented/s, capture to swap p50/p95 {median}/{p95} us",
                size.0, size.1
            );
            if let Ok(min) = std::env::var("TELEPORT_BENCH_MIN_FPS") {
                ensure!(
                    presented >= min.parse::<f64>()?,
                    "missed minimum frame rate"
                );
            }
            if let Ok(max) = std::env::var("TELEPORT_BENCH_MAX_P95_US") {
                ensure!(p95 <= max.parse::<u64>()?, "exceeded p95 latency budget");
            }
            ensure!(
                !ZERO_COPY_FAILED.load(Ordering::Relaxed) && PUSHED.load(Ordering::Relaxed) > 0
            );
            Ok(())
        };
        tokio::select! {
            result = crate::host::run(*options) => { result?; anyhow::bail!("host exited early") },
            result = tokio::time::timeout(Duration::from_secs(30), client) => result?,
        }
    }

    /// High refresh rates: a 2560x1440 (`TELEPORT_BENCH_SIZE`) DMA-BUF source
    /// at 60/120/180/240 FPS (`TELEPORT_BENCH_FPS`) through NVENC or VA-API.
    /// Reports frames encoded against frames captured, so a rate limit or a
    /// slow stage shows up as a lower ratio. Static content: NVENC's own cost on busy
    /// content is higher than here.
    #[test]
    #[ignore = "benchmark; requires NVENC or VA-API and an EGL device exporting DMA-BUFs"]
    fn high_rate_capture_benchmark() -> Result<()> {
        if std::env::var("TELEPORT_TEST_HARDWARE").as_deref() != Ok("1") {
            eprintln!("SKIP: set TELEPORT_TEST_HARDWARE=1 on a machine with NVENC or VA-API");
            return Ok(());
        }
        test_tracing();
        gst::init()?;
        ZERO_COPY_FAILED.store(false, Ordering::Relaxed);
        let seconds: f64 = std::env::var("TELEPORT_BENCH_SECONDS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(4.0);
        let rates: Vec<u32> = std::env::var("TELEPORT_BENCH_FPS")
            .ok()
            .map(|list| list.split(',').filter_map(|fps| fps.parse().ok()).collect())
            .unwrap_or_else(|| vec![60, 120, 180, 240]);
        let size = std::env::var("TELEPORT_BENCH_SIZE")
            .ok()
            .and_then(|size| {
                let (width, height) = size.split_once('x')?;
                Some((width.parse().ok()?, height.parse().ok()?))
            })
            .unwrap_or((2560, 1440));
        let (kind, node) = match std::env::var("TELEPORT_TEST_ENCODER").as_deref() {
            Ok("vaapi") => (
                EncoderKind::Vaapi,
                Some(
                    vaapi_test_node()
                        .context("no verified VA-API encoder on the requested render node")?,
                ),
            ),
            Ok("nvenc") | Err(_) => (EncoderKind::Nvidia, None),
            Ok(other) => anyhow::bail!("unsupported DMA-BUF encoder: {other}"),
        };
        let minimum = std::env::var("TELEPORT_BENCH_MIN_FPS")
            .ok()
            .map(|value| value.parse::<f64>())
            .transpose()?;
        ensure!(
            !rates.is_empty() && seconds.is_finite() && seconds > 0.0,
            "invalid benchmark settings"
        );
        for fps in rates {
            ensure!((1..=240).contains(&fps), "invalid capture rate");
            let capture = TestCapture::new(true, node.as_deref(), size)?
                .context("no EGL device exporting DMA-BUFs for the requested GPU")?;
            let (label, frames, cpu, capture, encode, pushed, decoded) =
                run_capture(kind, capture, size, fps, seconds)?;
            ensure!(
                label.ends_with(" DMA-BUF zero-copy"),
                "unexpected capture path: {label}"
            );
            check_colors(&decoded, &label)?;
            eprintln!(
                "BENCH {label} {}x{} at {fps}: {:.1} captured/s, {:.1} encoded/s ({:.1}%), CPU {cpu:.2} ms/frame, capture->packet {capture:.2} ms, submit->packet {encode:.2} ms",
                size.0,
                size.1,
                pushed as f64 / seconds,
                frames as f64 / seconds,
                frames as f64 * 100.0 / pushed.max(1) as f64,
            );
            if let Some(minimum) = minimum {
                ensure!(
                    frames as f64 / seconds >= minimum,
                    "{label} missed {minimum} FPS"
                );
            }
        }
        ensure!(
            !ZERO_COPY_FAILED.load(Ordering::Relaxed),
            "zero-copy fell back"
        );
        Ok(())
    }
}
fn neutral_frame(width: u32, height: u32, depth10: bool, chroma444: bool) -> Vec<u8> {
    let pixels = width as usize * height as usize;
    if chroma444 {
        let mut raw = vec![90; pixels];
        raw.extend(vec![128; pixels * 2]);
        return raw;
    }
    if depth10 {
        (0..pixels * 3 / 2)
            .flat_map(|index| {
                (if index < pixels {
                    256_u16 << 6
                } else {
                    512_u16 << 6
                })
                .to_le_bytes()
            })
            .collect()
    } else {
        let mut raw = vec![90; pixels];
        raw.extend(vec![128; pixels / 2]);
        raw
    }
}

/// Decode the synthetic stream with `name` and require timestamped frames of
/// the probe size (and, for output 3, GPU-resident frames).
fn probe_decoder(name: &str, format: VideoFormat, packets: &[&[u8]], output: i32) -> Result<()> {
    crate::ffmpeg::probing(|| probe_decoder_inner(name, format, packets, output))
}

fn probe_decoder_inner(
    name: &str,
    format: VideoFormat,
    packets: &[&[u8]],
    output: i32,
) -> Result<()> {
    let config = config(name, format, output);
    let mut decoder = Codec::new(config.clone())?;
    let mut frames = 0;
    for (index, packet) in packets.iter().enumerate() {
        decoder.submit(packet, index as u64 + 1)?;
        while let Some(frame) = decoder.receive()? {
            ensure!(
                (frame.width, frame.height) == (config.width, config.height),
                "invalid probe size"
            );
            ensure!(frame.pts.is_some(), "decoder lost frame timestamps");
            ensure!(
                output != 3 || frame.gpu.is_some(),
                "decoder did not keep frames on the GPU"
            );
            frames += 1;
        }
    }
    ensure!(frames > 0, "decoder produced no verified output");
    Ok(())
}

// A device can be temporarily unavailable during a GPU reset or when
// another session has exhausted the driver's surface budget.
const DECODER_RETRY: Duration = Duration::from_secs(30);

#[cfg(target_os = "linux")]
type GpuDecoderKey = (String, &'static str, bool, bool);
#[cfg(target_os = "linux")]
static GPU_DECODERS: Mutex<BTreeMap<GpuDecoderKey, (Instant, bool)>> = Mutex::new(BTreeMap::new());

/// Whether `name` (e.g. "vaapi@/dev/dri/renderD128", the presenter's own GPU)
/// decodes GPU-resident frames of `format`. Cached per process.
#[cfg(target_os = "linux")]
fn gpu_decoder_verified(name: &str, format: VideoFormat) -> bool {
    let mut cache = GPU_DECODERS.lock().unwrap();
    let key = (
        name.to_owned(),
        format.codec.track(),
        format.chroma444,
        format.ten_bit,
    );
    if let Some(&(at, verified)) = cache.get(&key)
        && (verified || at.elapsed() < DECODER_RETRY)
    {
        return verified;
    }
    let verified = match probe_packets(format)
        .and_then(|packets| probe_decoder(name, format, &packets, 3))
    {
        Ok(()) => {
            tracing::info!(decoder = name, codec = ?format.codec, "GPU-resident decoder produced verified output");
            true
        }
        Err(error) => {
            tracing::warn!(
                decoder = name,
                error = format!("{error:#}"),
                "GPU-resident decoder unavailable"
            );
            false
        }
    };
    cache.insert(key, (Instant::now(), verified));
    verified
}

fn hardware_decoders() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        let mut devices = vec!["cuda".to_owned()];
        devices.extend(crate::ffmpeg::vaapi::candidates("vaapi"));
        devices.push("qsv".to_owned());
        devices
    }
    #[cfg(windows)]
    {
        ["d3d11va", "cuda", "dxva2"].map(str::to_owned).to_vec()
    }
    #[cfg(target_os = "macos")]
    {
        vec!["videotoolbox".to_owned()]
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        vec!["cuda".into(), "vaapi".into(), "qsv".into()]
    }
}

/// Exercise all installed backends for an explicit doctor invocation only.
/// A successful probe requires actual output, not just codec registration.
pub(super) fn doctor_codecs(report: &mut Vec<String>) -> Result<()> {
    for codec in [VideoCodec::H264, VideoCodec::H265, VideoCodec::Av1] {
        let format = codec.into();
        let packets = probe_packets(format)?;
        let available = |names: Vec<String>| {
            if names.is_empty() {
                "none verified".to_owned()
            } else {
                names.join(", ")
            }
        };
        let decoders = hardware_decoders()
            .into_iter()
            .filter(|name| probe_decoder(name, format, &packets, 1).is_ok())
            .collect();
        report.push(format!(
            "FFmpeg {codec:?} hardware decode: {}",
            available(decoders)
        ));
        #[cfg(target_os = "linux")]
        {
            let encoders = [EncoderKind::Nvidia, EncoderKind::Qsv, EncoderKind::Vaapi]
                .into_iter()
                .filter_map(|kind| hardware_encoder(kind, format))
                .collect();
            report.push(format!(
                "FFmpeg {codec:?} hardware encode: {}",
                available(encoders)
            ));
        }
        let name = software_encoder(codec);
        let encoder = if !crate::ffmpeg::available(true, name) {
            "not installed".to_owned()
        } else {
            match crate::ffmpeg::probing(|| synthetic(format)) {
                Ok(_) => "verified".to_owned(),
                Err(error) => format!("failed ({error:#})"),
            }
        };
        let decoder = match probe_decoder("software", format, &packets, 1) {
            Ok(()) => "verified".to_owned(),
            Err(error) => format!("unavailable ({error:#})"),
        };
        report.push(format!(
            "FFmpeg {codec:?} software encode ({name}): {encoder}, decode: {decoder}"
        ));
    }
    Ok(())
}

type DecoderKey = (bool, &'static str, bool, bool, bool);
static DECODERS: Mutex<BTreeMap<DecoderKey, (Instant, String)>> = Mutex::new(BTreeMap::new());

fn invalidate_decoder(name: &str, format: VideoFormat) {
    let key = (
        false,
        format.codec.track(),
        format.hdr(),
        format.chroma444,
        format.ten_bit,
    );
    let mut cache = DECODERS.lock().unwrap();
    if cache.get(&key).is_some_and(|(_, cached)| cached == name) {
        cache.remove(&key);
    }
    #[cfg(target_os = "linux")]
    GPU_DECODERS.lock().unwrap().insert(
        (
            name.to_owned(),
            format.codec.track(),
            format.chroma444,
            format.ten_bit,
        ),
        (Instant::now(), false),
    );
}

pub(super) fn select_decoder(software: bool, format: VideoFormat) -> Result<String> {
    format.validate()?;
    let mut cache = DECODERS.lock().unwrap();
    let key = (
        software,
        format.codec.track(),
        format.hdr(),
        format.chroma444,
        format.ten_bit,
    );
    if let Some((at, name)) = cache.get(&key)
        && (software || name != "software" || at.elapsed() < DECODER_RETRY)
    {
        return Ok(name.clone());
    }
    let packets = probe_packets(format)?;
    let hardware = if software {
        Vec::new()
    } else {
        hardware_decoders()
    };
    let mut last = None;
    for name in hardware.iter().map(String::as_str).chain(["software"]) {
        match probe_decoder(name, format, &packets, output_format(format, false)) {
            // A forced software check (`teleport doctor`, host start) is not
            // a decoder choice worth reporting at info.
            Ok(()) if software => {
                tracing::debug!(backend="ffmpeg", decoder=name, codec=?format.codec, chroma444=format.chroma444, ten_bit=format.ten_bit, "direct decoder produced verified output");
                cache.insert(key, (Instant::now(), name.into()));
                return Ok(name.into());
            }
            Ok(()) => {
                tracing::info!(backend="ffmpeg", decoder=name, codec=?format.codec, chroma444=format.chroma444, ten_bit=format.ten_bit, "direct decoder produced verified output");
                cache.insert(key, (Instant::now(), name.into()));
                return Ok(name.into());
            }
            Err(error) => {
                tracing::warn!(
                    decoder = name,
                    error = format!("{error:#}"),
                    "FFmpeg decoder unavailable; trying fallback"
                );
                last = Some(error);
            }
        }
    }
    Err(last.context("no FFmpeg decoder candidates")?)
}

/// Decoder output for `format` without GPU frames: P010 for HDR, RGB24 for
/// 4:4:4 (NV12 would halve its chroma again), else NV12 or RGB24 (10-bit SDR
/// too: swscale dithers it to 8 bits).
fn output_format(format: VideoFormat, nv12: bool) -> i32 {
    if format.hdr() {
        2
    } else if nv12 && !format.chroma444 {
        1
    } else if format.chroma444 {
        0
    } else {
        1
    }
}

fn use_cpu_output(config: &mut Config) {
    if config.output == 3 {
        // Linux probed NV12 upload before selecting GL interop. The native
        // Mac path can run even on an SDL renderer without NV12 textures.
        config.output = if config.chroma444 || config.name == "videotoolbox" {
            0
        } else {
            1
        };
    }
}

fn decoder_label(config: &Config) -> String {
    format!(
        "ffmpeg:{}{}{}:{}",
        config.codec.track(),
        if config.chroma444 { " 4:4:4" } else { "" },
        if config.ten_bit { " 10-bit" } else { "" },
        config.name
    )
}

#[cfg(all(test, target_os = "macos"))]
#[test]
#[ignore = "requires VideoToolbox GPU decoding on a Mac"]
fn videotoolbox_preserves_the_pixel_buffer_through_decoder_teardown() -> Result<()> {
    for codec in [VideoCodec::H264, VideoCodec::H265] {
        let format = VideoFormat::from(codec);
        // The selection probe runs before native presentation is considered.
        probe_decoder(
            "videotoolbox",
            format,
            &probe_packets(format)?,
            output_format(format, false),
        )?;
        let mut decoder = Codec::new(config("videotoolbox", format, 3))?;
        let mut held = None;
        for (i, packet) in probe_packets(format)?.into_iter().enumerate() {
            decoder.submit(packet, i as u64)?;
            while let Some(frame) = decoder.receive()? {
                ensure!(frame.bytes.is_empty(), "unexpected CPU download");
                held = frame.gpu;
            }
        }
        drop(decoder);
        let frame = held.context("VideoToolbox returned no native surface")?;
        let (_, width, height, _) = frame.videotoolbox_image()?;
        assert_eq!((width, height), probe_size(format));
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn metal_upload_fallback_preserves_non_surface_output_modes() {
    let format = VideoFormat::from(VideoCodec::H265);
    for (before, after) in [(0, 0), (1, 1), (2, 2), (3, 0)] {
        let mut config = config("videotoolbox", format, before);
        use_cpu_output(&mut config);
        assert_eq!(config.output, after);
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
#[ignore = "requires CUDA or VA-API decoding"]
fn gpu_presentation_fallback_downloads_the_next_frame_in_place() -> Result<()> {
    if std::env::var("TELEPORT_TEST_HARDWARE").as_deref() != Ok("1") {
        eprintln!("SKIP: set TELEPORT_TEST_HARDWARE=1");
        return Ok(());
    }
    let mut backends = vec!["cuda".to_owned()];
    backends.extend(crate::ffmpeg::vaapi::candidates("vaapi"));
    let format = VideoFormat::from(VideoCodec::H264);
    let mut verified = 0;
    for name in backends {
        if !gpu_decoder_verified(&name, format) {
            continue;
        }
        let mut decoder = Codec::new(config(&name, format, 3))?;
        let mut downloaded = false;
        for (i, packet) in probe_packets(format)?.into_iter().enumerate() {
            decoder.submit(packet, i as u64)?;
            while let Some(frame) = decoder.receive()? {
                if decoder.config.output == 3 {
                    ensure!(frame.gpu.is_some(), "expected a GPU surface");
                    use_cpu_output(&mut decoder.config);
                } else {
                    ensure!(
                        frame.gpu.is_none()
                            && frame.bytes.len() == (frame.width * frame.height * 3 / 2) as usize,
                        "expected downloaded NV12"
                    );
                    downloaded = true;
                }
            }
        }
        ensure!(
            downloaded,
            "{name} could not switch output without reopening"
        );
        eprintln!("PASS {name}: GPU surface followed by downloaded NV12");
        verified += 1;
    }
    ensure!(verified > 0, "no CUDA or VA-API hardware decoder verified");
    Ok(())
}

#[cfg(all(test, not(windows)))]
#[tokio::test]
#[ignore = "requires FFmpeg software codecs and GStreamer appsrc/appsink"]
async fn gpu_replacement_changes_output_without_rebuilding_the_pipeline() -> Result<()> {
    gst::init()?;
    for chroma444 in [false, true] {
        let format = VideoFormat {
            codec: VideoCodec::H264,
            chroma444,
            ..Default::default()
        };
        let stats = Arc::new(crate::stats::StreamStats::default());
        let (pipeline, source, image) = decoder(true, stats.clone(), format, false, false, None)?;
        // Simulate the old GPU decoder's requested output. Its replacement
        // and all subsequent frame delivery use the actual FFmpeg pipeline.
        let state = state(&pipeline.0).unwrap();
        state.codec.lock().unwrap().config.output = 3;
        super::reset_decoder_with_fallback(&source, stats.clone(), Some("software")).await?;
        for packet in probe_packets(format)? {
            let key = stats.received(packet.len(), 7);
            let mut buffer = gst::Buffer::from_slice(packet);
            stamp_video_buffer(buffer.get_mut().unwrap(), key);
            source.push_buffer(buffer)?;
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while stats.ready_frames.load(Ordering::Relaxed) == 0 {
            pipeline.error()?;
            ensure!(Instant::now() < deadline, "replacement decoder stalled");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let frame = image.lock().unwrap().take().unwrap();
        assert_eq!(frame.video_group, Some(7));
        assert_eq!(frame.nv12.is_some(), !chroma444);
        assert_eq!(!frame.data.is_empty(), chroma444);
        assert!(frame.gpu.is_none());
        assert_eq!(stats.decode_errors.load(Ordering::Relaxed), 0);
    }
    Ok(())
}

#[cfg(all(test, windows))]
#[test]
fn d3d11va_interop_failure_keeps_decoder_and_changes_output_once() {
    let mut cfg = config("d3d11va", VideoCodec::H264.into(), 3);
    use_cpu_output(&mut cfg);
    use_cpu_output(&mut cfg);
    assert_eq!(cfg.name, "d3d11va");
    assert_eq!(cfg.output, 1);
    for output in [0, 1, 2] {
        cfg.output = output;
        use_cpu_output(&mut cfg);
        assert_eq!(cfg.output, output);
    }
}

#[cfg(all(test, windows))]
#[test]
fn windows_worker_delivers_video_after_reset() -> Result<()> {
    for codec in [VideoCodec::H264, VideoCodec::H265, VideoCodec::Av1] {
        let format = VideoFormat::from(codec);
        let stats = Arc::new(crate::stats::StreamStats::default());
        let (pipeline, source, image) = decoder(true, stats.clone(), format, true, false, None)?;
        for group in [1, 2] {
            if group == 2 {
                source.reset(&stats, Some("software"))?;
            }
            for packet in probe_packets(format)? {
                let key = stats.received(packet.len(), group);
                source.push(bytes::Bytes::from_static(packet), key)?;
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                pipeline.error()?;
                if let Some(frame) = image.lock().unwrap().take()
                    && frame.video_group == Some(group)
                {
                    assert!(frame.nv12.is_some());
                    break;
                }
                ensure!(Instant::now() < deadline, "{codec:?} stalled after reset");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(stats.decode_errors.load(Ordering::Relaxed), 0);
        }
    }
    Ok(())
}

/// Probe results may be stale by the time a window opens, for example when
/// another display has taken the last hardware decoder session.
fn open_decoder(
    selected: &str,
    gpu: Option<&str>,
    format: VideoFormat,
    nv12: bool,
) -> Result<Codec> {
    if let Some(name) = gpu {
        match Codec::new(config(name, format, 3)) {
            Ok(codec) => return Ok(codec),
            Err(error) => {
                invalidate_decoder(name, format);
                tracing::warn!(%error, name, "GPU decoder open failed; trying CPU upload")
            }
        }
    }
    let output = if !nv12 && !format.hdr() {
        0
    } else {
        output_format(format, nv12)
    };
    if selected != "software" {
        match Codec::new(config(selected, format, output)) {
            Ok(codec) => return Ok(codec),
            Err(error) => {
                invalidate_decoder(selected, format);
                tracing::warn!(%error, selected, "hardware decoder open failed; trying software")
            }
        }
    }
    Codec::new(config("software", format, output))
}

#[cfg(test)]
#[test]
#[ignore = "requires FFmpeg H.264 software decoding"]
fn unavailable_cached_decoder_falls_back_to_compatible_upload() -> Result<()> {
    let format = VideoFormat::from(VideoCodec::H264);
    for (nv12, expected) in [(false, 0), (true, 1)] {
        let decoder = open_decoder("missing-device", Some("missing-device"), format, nv12)?;
        assert_eq!(decoder.config.name, "software");
        assert_eq!(decoder.config.output, expected);
    }
    Ok(())
}

pub(super) fn decoder(
    software: bool,
    stats: Arc<crate::stats::StreamStats>,
    format: VideoFormat,
    nv12: bool,
    native: bool,
    gpu: Option<&str>,
) -> Result<(Pipeline, AppSrc, LatestImage)> {
    format.validate()?;
    ensure!(
        !native
            || (cfg!(target_os = "macos") && !software && !format.depth10() && !format.chroma444),
        "native Metal surfaces require macOS hardware decoding of 8-bit 4:2:0 SDR"
    );
    let selected = select_decoder(software, format)?;
    // GPU-resident frames only for an 8-bit decode on the presenter's own GPU
    // ("cuda", or "vaapi@<render node>" of its EGL display).
    #[cfg(target_os = "linux")]
    // 4:4:4 and 10-bit SDR stay on the GPU only through CUDA (three planes,
    // or 16-bit ones, into GL); the VA-API presenter imports 8-bit NV12
    // layers, so those are converted on the CPU.
    let gpu = gpu.filter(|preferred| {
        !software
            && !format.hdr()
            && (!(format.chroma444 || format.ten_bit) || *preferred == "cuda")
            && (*preferred == selected || gpu_decoder_verified(preferred, format))
    });
    #[cfg(not(target_os = "linux"))]
    let gpu = if native && selected == "videotoolbox" {
        Some("videotoolbox")
    } else {
        gpu.filter(|preferred| !format.depth10() && !format.chroma444 && *preferred == selected)
    };
    let codec = open_decoder(&selected, gpu, format, nv12)?;
    if selected != "software" && codec.config.name == "software" {
        stats.software_fallback.store(true, Ordering::Relaxed);
    }
    let label = decoder_label(&codec.config);
    let state = Arc::new(State {
        codec: Mutex::new(codec),
        #[cfg(target_os = "linux")]
        keyframe: Default::default(),
        #[cfg(target_os = "linux")]
        key_interval: Default::default(),
        #[cfg(target_os = "linux")]
        frame_timing: Default::default(),
        #[cfg(target_os = "linux")]
        metrics: None,
        #[cfg(target_os = "linux")]
        reopen: Default::default(),
    });
    *stats.decoder.lock().unwrap() = label;
    #[cfg(windows)]
    return super::direct::decoder(state, stats);
    #[cfg(not(windows))]
    scheduled_decoder(state, stats, format, native)
}

#[cfg(not(windows))]
fn scheduled_decoder(
    state: Arc<State>,
    stats: Arc<crate::stats::StreamStats>,
    format: VideoFormat,
    native: bool,
) -> Result<(Pipeline, AppSrc, LatestImage)> {
    let pipeline = Pipeline(gst::parse::launch(&format!(
        "appsrc name=in is-live=true format=time max-bytes=8388608 block=false caps={},stream-format=byte-stream,alignment=au ! appsink name=compressed sync=false max-buffers=1 drop=false",
        compressed_caps(format.codec)
    ))?.downcast::<gst::Pipeline>().map_err(|_| anyhow::anyhow!("not a pipeline"))?);
    attach(&pipeline.0, state.clone());
    let source = pipeline
        .0
        .by_name("in")
        .unwrap()
        .downcast::<AppSrc>()
        .unwrap();
    let sink = pipeline
        .0
        .by_name("compressed")
        .unwrap()
        .downcast::<AppSink>()
        .unwrap();
    let image: LatestImage = Arc::new(Mutex::new(None));
    let latest = image.clone();
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Flushing)?;
                let process = || -> Result<()> {
                    let buffer = sample
                        .buffer()
                        .context("compressed sample missing buffer")?;
                    let key = video_reference(buffer).context("missing receive identity")?;
                    let bytes = buffer.map_readable()?;
                    decode_unit(&state, &stats, &latest, bytes.as_slice(), key, native)
                };
                // One corrupt or truncated access unit must not end the session.
                // The receiver sees the counter, abandons this GOP and resets
                // the decoder at the next keyframe; its recovery budget still
                // ends sessions whose decoder never makes progress.
                if let Err(error) = process() {
                    decode_failed(&stats, &error);
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    pipeline.0.set_state(gst::State::Playing)?;
    Ok((pipeline, source, image))
}

pub(super) fn decode_failed(stats: &crate::stats::StreamStats, error: &anyhow::Error) {
    tracing::warn!(%error, "direct FFmpeg decode failed; recovering at next keyframe");
    stats.decode_errors.fetch_add(1, Ordering::Relaxed);
}

pub(super) fn decode_unit(
    state: &State,
    stats: &crate::stats::StreamStats,
    latest: &LatestImage,
    bytes: &[u8],
    key: u64,
    native: bool,
) -> Result<()> {
    #[cfg(not(target_os = "macos"))]
    let _ = native;
    stats.decoder_entered(key);
    let mut codec = state.codec.lock().unwrap();
    // A recovery at the keyframe boundary may have replaced
    // GPU surfaces with a CPU-backed decoder in this pipeline.
    let output = codec.config.output;
    codec.submit(bytes, key)?;
    while let Some(frame) = codec.receive()? {
        if let Some(key) = frame.pts {
            stats.decoder_output(key);
        }
        let stale = frame
            .pts
            .and_then(|key| stats.frame_age(key))
            .is_some_and(|age| age > Duration::from_millis(250));
        let (group, latency) = stats.decoded_with_latency(frame.pts);
        if stale {
            stats.stale_frames.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let width = frame.width;
        let height = frame.height;
        let mut data = frame.bytes;
        let mut nv12 = None;
        let mut hdr = None;
        let gpu_frame = frame.gpu;
        let stride = width as usize
            * if output == 0 {
                3
            } else if output == 2 {
                2
            } else {
                1
            };
        if output == 3 {
            ensure!(gpu_frame.is_some(), "decoder returned no GPU frame");
        } else if output != 0 {
            ensure!(
                data.len() == stride * height as usize * 3 / 2,
                "invalid direct decoder plane size"
            );
            let uv = data.split_off(stride * height as usize);
            if output == 2 {
                hdr = Some(HdrImage {
                    y: std::mem::take(&mut data),
                    uv,
                    y_stride: stride,
                    uv_stride: stride,
                });
            } else {
                nv12 = Some(Nv12Image {
                    y: std::mem::take(&mut data),
                    uv,
                    y_stride: stride,
                    uv_stride: stride,
                });
            }
        }
        #[cfg(target_os = "macos")]
        let (surface, gpu_frame) = if native {
            (
                gpu_frame.map(|f| NativeSurface::VideoToolbox(Arc::new(f))),
                None,
            )
        } else {
            (None, gpu_frame)
        };
        #[cfg(not(target_os = "macos"))]
        let surface = None;
        let mut latest = latest.lock().unwrap();
        if latest.is_some() {
            stats.overwritten_frames.fetch_add(1, Ordering::Relaxed);
        }
        *latest = Some(Image {
            decoded_at: Instant::now(),
            latency,
            decoder_recovery: stats.decoder_recoveries.load(Ordering::Relaxed),
            video_group: group,
            data,
            width,
            height,
            stride,
            hdr,
            nv12,
            surface,
            gpu: gpu_frame,
        });
        if group.is_some() {
            stats.ready_frames.fetch_add(1, Ordering::Relaxed);
        }
        drop(latest);
        wake_presenter();
    }
    Ok(())
}

/// Test instrumentation only. Production retries are scoped to the source,
/// encoder and negotiated format, so one bad monitor cannot poison others.
#[cfg(all(test, target_os = "linux"))]
static ZERO_COPY_FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ImportPath {
    source: String,
    encoder: String,
    size: (u32, u32),
    chroma444: bool,
    ten_bit: bool,
}

#[cfg(target_os = "linux")]
impl ImportPath {
    fn new(source: &str, config: &Config) -> Self {
        Self {
            // Reopening PipeWire changes the fd, not the monitor's node.
            source: source
                .split_ascii_whitespace()
                .filter(|field| !field.starts_with("fd="))
                .collect::<Vec<_>>()
                .join(" "),
            encoder: config.name.clone(),
            size: (config.width, config.height),
            chroma444: config.chroma444,
            ten_bit: config.ten_bit,
        }
    }

    fn cooling_down(&self, now: Instant) -> bool {
        let mut failures = IMPORT_FAILURES.lock().unwrap();
        failures.retain(|_, retry| *retry > now);
        failures.contains_key(self)
    }

    fn failed(&self, now: Instant) {
        #[cfg(test)]
        ZERO_COPY_FAILED.store(true, Ordering::Relaxed);
        IMPORT_FAILURES
            .lock()
            .unwrap()
            .insert(self.clone(), now + Duration::from_secs(30));
    }
}

#[cfg(target_os = "linux")]
static IMPORT_FAILURES: Mutex<BTreeMap<ImportPath, Instant>> = Mutex::new(BTreeMap::new());

/// How long a new DMA-BUF capture may take to encode its first frame before
/// it is trusted; a failure within this window falls back to CPU capture.
#[cfg(target_os = "linux")]
const DMABUF_VERIFY: Duration = Duration::from_secs(2);

/// Static-scene refinement (parsec-comparison G9): once the screen has been
/// still this long (the first capture keepalive, 250 ms after the last
/// change, qualifies), the still frame is encoded again back to back...
#[cfg(target_os = "linux")]
const REFINE_AFTER: Duration = Duration::from_millis(200);
/// ...this many times. Each repeat is an ordinary P-frame at the frame
/// budget, so the burst spends what the idle link would have carried, and
/// stops at once when a new frame is captured.
#[cfg(target_os = "linux")]
const REFINE_FRAMES: u32 = 8;
/// Only below this many bits per pixel and frame: above it the still frame
/// is already sharp (NVENC: ~50 dB at 1440p60 20 Mbps, where a burst bought
/// 0.2 dB for 375 kB).
#[cfg(target_os = "linux")]
const REFINE_MAX_BITS_PER_PIXEL: f64 = 0.05;

/// Tests: refinement frames encoded by this process.
#[cfg(all(test, target_os = "linux"))]
static REFINED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Tracks whether captured frames change, to refine a still screen once.
#[cfg(target_os = "linux")]
struct Refiner {
    /// Zero-copy capture: the previous frame's memory address and buffer
    /// offset (pipewiresrc: the compositor's frame sequence). PipeWire
    /// keepalive repeats (and the cursor probe's) share both. No reference
    /// is kept: holding the compositor's buffer starved capture (KWin
    /// delivered 6 instead of ~260 frames in 5 s).
    last_memory: Option<(usize, u64)>,
    /// CPU capture: a hash of every fourth row of the previous frame. A
    /// change it misses only costs a needless refinement.
    last_hash: u64,
    changed_at: Instant,
    refined: bool,
}

#[cfg(target_os = "linux")]
impl Refiner {
    fn new() -> Self {
        Self {
            last_memory: None,
            last_hash: 0,
            changed_at: Instant::now(),
            refined: false,
        }
    }

    /// Whether this frame (`raw` for CPU capture) repeats the previous one.
    fn unchanged(&mut self, sample: &gst::Sample, raw: &[u8], width: usize) -> bool {
        let unchanged = if raw.is_empty() {
            let Some(frame) = sample
                .buffer()
                .filter(|buffer| buffer.n_memory() > 0)
                .map(|buffer| (buffer.peek_memory(0).as_ptr() as usize, buffer.offset()))
            else {
                return false;
            };
            let same = self.last_memory == Some(frame);
            self.last_memory = Some(frame);
            same
        } else {
            let hash = raw
                .chunks(width.max(1))
                .step_by(4)
                .flat_map(|row| row.chunks(8))
                .fold(0xcbf2_9ce4_8422_2325_u64, |hash, word| {
                    let mut bytes = [0; 8];
                    bytes[..word.len()].copy_from_slice(word);
                    (hash ^ u64::from_ne_bytes(bytes)).wrapping_mul(0x0100_0000_01b3)
                });
            let same = hash == self.last_hash;
            self.last_hash = hash;
            same
        };
        if !unchanged {
            self.changed_at = Instant::now();
            self.refined = false;
        }
        unchanged
    }

    /// Skip even the CPU frame hash on encoders and rates that gain
    /// nothing from refinement (see docs/ffmpeg.md).
    fn eligible(config: &Config) -> bool {
        let bits_per_pixel = f64::from(config.kbps) * 1000.0
            / (f64::from(config.width) * f64::from(config.height) * f64::from(config.fps.max(1)));
        !config.name.contains("vaapi")
            && !config.name.contains("qsv")
            && bits_per_pixel < REFINE_MAX_BITS_PER_PIXEL
    }

    fn due(&mut self, unchanged: bool, config: &Config) -> bool {
        let due = unchanged
            && !self.refined
            && self.changed_at.elapsed() >= REFINE_AFTER
            && Self::eligible(config);
        self.refined |= due;
        due
    }
}

/// RGB DRM formats offered for DMA-BUF capture (KWin, Mutter and wlroots
/// share 8-bit desktops as one of these).
#[cfg(target_os = "linux")]
const DMABUF_FORMATS: [&str; 4] = ["XR24", "AR24", "XB24", "AB24"];

/// The DMA-BUF variant of a capture description, if the source can produce
/// DMA-BUFs: a PipeWire source without its system-memory caps (pipewiresrc
/// then offers our modifiers to the compositor), a KMS source of a linear
/// framebuffer with DMA-BUF caps instead of CPU ones
/// (`crate::kms::dmabuf_source`), or a test source that
/// already negotiates `memory:DMABuf`. `TELEPORT_CAPTURE_ZERO_COPY=0` opts
/// out.
#[cfg(target_os = "linux")]
fn dmabuf_source(source: &str) -> Option<String> {
    if std::env::var("TELEPORT_CAPTURE_ZERO_COPY").as_deref() == Ok("0") {
        return None;
    }
    if source.contains("memory:DMABuf") {
        return Some(source.into());
    }
    if let Some(source) = crate::kms::dmabuf_source(source) {
        return Some(source);
    }
    source
        .strip_suffix(&format!(" ! {}", crate::capture::PIPEWIRE_SYSTEM_MEMORY))
        .filter(|source| source.starts_with("pipewiresrc ") && !source.contains(" ! "))
        .map(Into::into)
}

/// `memory:DMABuf` caps listing every format/modifier `codec` can import, or
/// `None` when it can import none.
#[cfg(target_os = "linux")]
fn dmabuf_caps(codec: &mut Codec) -> Result<Option<gst::Caps>> {
    let mut formats = Vec::new();
    for name in DMABUF_FORMATS {
        let (fourcc, _) = gstreamer_video::dma_drm_fourcc_from_str(name)?;
        for modifier in codec.dmabuf_modifiers(fourcc)? {
            formats.push(gstreamer_video::dma_drm_fourcc_to_string(fourcc, modifier).to_string());
        }
    }
    if formats.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        gst::Caps::builder("video/x-raw")
            .features(["memory:DMABuf"])
            .field("format", "DMA_DRM")
            .field("drm-format", gst::List::new(formats))
            .build(),
    ))
}

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn gst_is_dmabuf_memory(memory: *mut gst::ffi::GstMemory) -> gst::glib::ffi::gboolean;
    fn gst_dmabuf_memory_get_fd(memory: *mut gst::ffi::GstMemory) -> std::ffi::c_int;
}

/// Describe a captured DMA-BUF sample for the encoder. The descriptors
/// belong to the sample, which must outlive their use.
#[cfg(target_os = "linux")]
fn dmabuf_frame(sample: &gst::Sample) -> Result<crate::ffmpeg::Dmabuf> {
    let info = gstreamer_video::VideoInfoDmaDrm::from_caps(
        sample.caps().context("missing capture caps")?,
    )?;
    let buffer = sample.buffer().context("missing capture buffer")?;
    // pipewiresrc (and any DMA-BUF producer) describes plane layout here.
    let meta = buffer
        .meta::<gstreamer_video::VideoMeta>()
        .context("DMA-BUF capture without plane layout")?;
    let planes = meta.n_planes() as usize;
    ensure!((1..=4).contains(&planes), "unsupported DMA-BUF plane count");
    let mut frame = crate::ffmpeg::Dmabuf {
        fds: [-1; 4],
        planes: planes as i32,
        fourcc: info.fourcc(),
        modifier: info.modifier(),
        width: info.width().try_into()?,
        height: info.height().try_into()?,
        crop_width: info.width().try_into()?,
        crop_height: info.height().try_into()?,
        ..Default::default()
    };
    for plane in 0..planes {
        let offset = meta.offset()[plane];
        let (memories, skip) = buffer
            .find_memory(offset..offset + 1)
            .context("DMA-BUF plane outside its buffer")?;
        let memory = buffer.peek_memory(memories.start);
        let pointer = memory.as_ptr() as *mut gst::ffi::GstMemory;
        ensure!(
            unsafe { gst_is_dmabuf_memory(pointer) } != 0,
            "capture memory is not a DMA-BUF"
        );
        frame.fds[plane] = unsafe { gst_dmabuf_memory_get_fd(pointer) };
        frame.offsets[plane] = (memory.offset() + skip).try_into()?;
        frame.pitches[plane] = meta.stride()[plane].try_into()?;
    }
    // The compositor may share a larger buffer than the visible area.
    if let Some(crop) = buffer.meta::<gstreamer_video::VideoCropMeta>() {
        let (x, y, width, height) = crop.rect();
        if width > 0 && height > 0 {
            frame.crop_x = x.try_into()?;
            frame.crop_y = y.try_into()?;
            frame.crop_width = width.try_into()?;
            frame.crop_height = height.try_into()?;
        }
    }
    Ok(frame)
}

/// Intra-refresh period (frames) for encoders that refresh instead of
/// sending periodic IDRs (parsec-comparison G7): one second, so a lost or
/// skipped frame heals within a second without an IDR burst. H.264 only:
/// FFmpeg's H.265 decoder (also under NVDEC and VA-API) drops every picture
/// after a missing reference, so H.265 needs an IDR anyway. VA-API and QSV
/// keep IDRs (FFmpeg exposes no intra refresh for them).
/// `TELEPORT_INTRA_REFRESH=0` turns it off.
#[cfg(target_os = "linux")]
fn intra_refresh_frames(name: &str, fps: u32) -> u32 {
    let enabled = std::env::var_os("TELEPORT_INTRA_REFRESH").is_none_or(|value| value != "0");
    if enabled && (name == "libx264" || name == "h264_nvenc") {
        fps.max(1)
    } else {
        0
    }
}

#[cfg(target_os = "linux")]
fn encoder_name(kind: EncoderKind, codec: VideoCodec) -> String {
    let prefix = match codec {
        VideoCodec::H264 => "h264",
        VideoCodec::H265 => "hevc",
        VideoCodec::Av1 => "av1",
    };
    match kind {
        EncoderKind::Nvidia => format!("{prefix}_nvenc"),
        EncoderKind::Qsv => format!("{prefix}_qsv"),
        EncoderKind::Vaapi => format!("{prefix}_vaapi"),
        _ => software_encoder(codec).into(),
    }
}

/// Probe the entire codec on each VA device. A working device context alone
/// does not guarantee support for a codec, profile or import modifier.
#[cfg(target_os = "linux")]
fn encoder_names(kind: EncoderKind, codec: VideoCodec) -> Vec<String> {
    let base = encoder_name(kind, codec);
    if matches!(kind, EncoderKind::Vaapi) {
        crate::ffmpeg::vaapi::candidates(&base)
    } else {
        vec![base]
    }
}

/// Opens `config` and requires a keyframe from three neutral frames.
#[cfg(target_os = "linux")]
fn probe_encoder(config: &Config) -> Result<()> {
    crate::ffmpeg::probing(|| probe_encoder_inner(config))
}

#[cfg(target_os = "linux")]
fn probe_encoder_inner(config: &Config) -> Result<()> {
    let mut codec = Codec::new(config.clone())?;
    let raw = neutral_frame(
        config.width,
        config.height,
        config.hdr || config.ten_bit,
        config.chroma444,
    );
    let mut emitted = false;
    for n in 0..3 {
        codec.submit(&raw, n)?;
        while let Some(packet) = codec.receive()? {
            emitted |= packet.key;
        }
    }
    ensure!(emitted, "encoder produced no independent keyframe");
    Ok(())
}

/// The first hardware encoder for an 8-bit SDR `format` (codec and chroma),
/// in the order `encoder` tries them for `kind`, probed at a small size
/// (720p). `None` when only software would encode it. Cached per process:
/// hosts advertise this to clients choosing a codec automatically.
#[cfg(target_os = "linux")]
pub(super) fn hardware_encoder(kind: EncoderKind, format: VideoFormat) -> Option<String> {
    type Cache = BTreeMap<(String, &'static str, bool, bool), (Instant, Option<String>)>;
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let mut cache = CACHE.get_or_init(Mutex::default).lock().unwrap();
    let codec = format.codec;
    let key = (
        format!("{kind:?}"),
        codec.track(),
        format.chroma444,
        format.ten_bit,
    );
    if let Some((at, found)) = cache.get(&key)
        && (found.is_some() || at.elapsed() < Duration::from_secs(30))
    {
        return found.clone();
    }
    let kinds: &[EncoderKind] = match kind {
        EncoderKind::Auto => &[EncoderKind::Nvidia, EncoderKind::Qsv, EncoderKind::Vaapi],
        EncoderKind::Software => &[],
        _ => std::slice::from_ref(&kind),
    };
    let format = VideoFormat {
        dynamic_range: crate::protocol::DynamicRange::Sdr,
        ..format
    };
    let found = kinds.iter().flat_map(|&choice| encoder_names(choice, codec)).find_map(|name| {
        let config = Config {
            encoder: true,
            name,
            width: 1280,
            height: 720,
            fps: 60,
            kbps: 8000,
            gop: 60,
            ..config("", format, 1)
        };
        match probe_encoder(&config) {
            Ok(()) => Some(config.name),
            Err(error) => {
                tracing::debug!(encoder = %config.name, error = format!("{error:#}"), "no hardware encoder");
                None
            }
        }
    });
    tracing::debug!(?codec, chroma444 = format.chroma444, ten_bit = format.ten_bit, encoder = ?found, "hardware encoder probe");
    cache.insert(key, (Instant::now(), found.clone()));
    found
}

/// Try GPU-native capture first on import-capable encoders. Quick Sync
/// requires CPU capture today, so prefer VA-API for DMA-BUF inputs. Keep
/// the existing order on system-memory sources and respect explicit choices.
#[cfg(target_os = "linux")]
fn encoder_candidates(
    kind: EncoderKind,
    dmabuf: bool,
    cpu: bool,
    chroma444: bool,
) -> Vec<(EncoderKind, bool)> {
    use EncoderKind::*;
    let kinds: &[EncoderKind] = match kind {
        Auto => &[Nvidia, Qsv, Vaapi, Software],
        _ => std::slice::from_ref(&kind),
    };
    let mut candidates = Vec::new();
    if dmabuf {
        for &candidate in kinds {
            if matches!(candidate, Nvidia) || (matches!(candidate, Vaapi) && !chroma444) {
                candidates.push((candidate, true));
            }
        }
    }
    if cpu {
        candidates.extend(kinds.iter().map(|&candidate| (candidate, false)));
    }
    candidates
}

/// Cache the result of exercising a candidate, never the selection itself.
/// Recheck unavailable hardware after a short cooldown and always try the
/// remaining candidates if a previously working encoder now fails to open.
#[cfg(target_os = "linux")]
fn cached_open<T>(
    config: &Config,
    auto_hardware: bool,
    open: impl FnOnce(bool) -> Result<T>,
) -> Result<T> {
    type Key = (String, bool, bool, bool, bool, u32, u32, u32, u32, i32, u32);
    static PROBES: Mutex<BTreeMap<Key, (Instant, bool)>> = Mutex::new(BTreeMap::new());
    let key = (
        config.name.clone(),
        config.gpu_input,
        config.hdr,
        config.chroma444,
        config.ten_bit,
        config.width,
        config.height,
        config.fps,
        config.kbps,
        config.preset.level(),
        config.intra_refresh,
    );
    let cached = {
        let mut probes = PROBES.lock().unwrap();
        let now = Instant::now();
        probes.retain(|_, (expiry, _)| *expiry > now);
        probes.get(&key).map(|&(_, ok)| ok)
    };
    if auto_hardware && cached == Some(false) {
        anyhow::bail!("recent encoder failure; retrying after cooldown");
    }
    let result = open(cached != Some(true));
    let ttl = Duration::from_secs(if result.is_ok() { 120 } else { 10 });
    PROBES
        .lock()
        .unwrap()
        .insert(key, (Instant::now() + ttl, result.is_ok()));
    result
}

#[cfg(target_os = "linux")]
pub(super) fn encoder(
    source: &str,
    size: (u32, u32),
    fps: u32,
    bitrate: u32,
    track: moq_net::track::Producer,
    choice: impl Into<EncoderChoice>,
    format: VideoFormat,
) -> Result<Pipeline> {
    let EncoderChoice {
        kind,
        preset,
        frame_timing,
    } = choice.into();
    format.validate()?;
    crate::protocol::validate_video_size(size.0, size.1)?;
    let zero_copy = dmabuf_source(source).filter(|_| !format.hdr());
    // Tiled KMS framebuffers cannot be fed through the CPU fallback.
    let cpu = !source.contains("video/x-raw(memory:DMABuf)");
    let choices = encoder_candidates(kind, zero_copy.is_some(), cpu, format.chroma444);
    let mut last = None;
    for (choice, gpu_input, name) in choices.into_iter().flat_map(|(choice, gpu_input)| {
        encoder_names(choice, format.codec)
            .into_iter()
            .map(move |name| (choice, gpu_input, name))
    }) {
        let intra_refresh = intra_refresh_frames(&name, fps);
        let config = Config {
            encoder: true,
            gpu_input,
            name,
            width: size.0,
            height: size.1,
            fps,
            kbps: bitrate,
            // The callback forces IDRs at the session interval (see State::
            // key_interval); this is only a ceiling the encoder never reaches.
            gop: fps.saturating_mul(10).max(1),
            preset,
            intra_refresh,
            ..config("", format, 1)
        };
        let import = zero_copy
            .as_deref()
            .filter(|_| gpu_input)
            .map(|source| (source, ImportPath::new(source, &config)));
        if let Some((_, path)) = &import
            && cpu
            && path.cooling_down(Instant::now())
        {
            continue;
        }
        let auto_hardware =
            matches!(kind, EncoderKind::Auto) && !matches!(choice, EncoderKind::Software);
        let mut codec = match cached_open(&config, auto_hardware, |probe| {
            if probe {
                probe_encoder(&config)?;
            }
            Codec::new(config.clone())
        }) {
            Ok(codec) => codec,
            Err(error) => {
                tracing::debug!(encoder=%config.name, gpu_input, error=format!("{error:#}"), "FFmpeg encoder unavailable");
                last = Some(error.context(format!("could not open {}", config.name)));
                continue;
            }
        };
        if let Some((dmabuf, path)) = import {
            let attempt = dmabuf_caps(&mut codec).and_then(|caps| {
                let caps =
                    caps.context("encoder GPU imports none of the offered DMA-BUF formats")?;
                start(
                    dmabuf,
                    Some((caps, path.clone())),
                    codec,
                    size,
                    fps,
                    bitrate,
                    track.clone(),
                    format,
                )
            });
            match attempt {
                Ok(pipeline) => return Ok(frame_timing_on(pipeline, frame_timing)),
                Err(error) => {
                    path.failed(Instant::now());
                    tracing::warn!(
                        encoder = %config.name, error = format!("{error:#}"),
                        "DMA-BUF capture unavailable on this encoder; trying remaining paths"
                    );
                    last = Some(error);
                    continue;
                }
            }
        }
        return start(source, None, codec, size, fps, bitrate, track, format)
            .map(|pipeline| frame_timing_on(pipeline, frame_timing));
    }
    Err(last
        .unwrap_or_else(|| anyhow::anyhow!("no encoder supports this capture source and format")))
}

#[cfg(target_os = "linux")]
fn frame_timing_on(pipeline: Pipeline, enabled: bool) -> Pipeline {
    if enabled && let Some(state) = state(&pipeline.0) {
        state.set_frame_timing();
    }
    pipeline
}

/// A single contiguous CPU buffer in native FFmpeg layout needs no
/// repacking. Honour custom GStreamer plane offsets and padded strides.
#[cfg(target_os = "linux")]
fn packed_len(
    planes: &[(usize, usize)],
    stride: usize,
    height: usize,
    offsets: &[usize],
    strides: &[i32],
) -> Option<usize> {
    let mut len = 0;
    for &(plane, divisor) in planes {
        if *offsets.get(plane)? != len || usize::try_from(*strides.get(plane)?).ok()? != stride {
            return None;
        }
        len += stride * (height / divisor);
    }
    Some(len)
}

#[cfg(target_os = "linux")]
fn starts_group(codec: VideoCodec, intra_refresh: bool, key: bool, bytes: &[u8]) -> bool {
    // With intra refresh, encoders also flag refresh starts as key frames.
    key && (!intra_refresh || crate::protocol::keyframe(codec, bytes))
}

/// Build and start the capture → encode pipeline around an open encoder.
/// With `dmabuf` caps the source must produce DMA-BUFs, which go to the
/// encoder's GPU without a CPU copy; the first frame is verified before
/// returning (an error means: fall back to CPU capture).
#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn start(
    source: &str,
    dmabuf: Option<(gst::Caps, ImportPath)>,
    codec: Codec,
    size: (u32, u32),
    fps: u32,
    bitrate: u32,
    mut track: moq_net::track::Producer,
    format: VideoFormat,
) -> Result<Pipeline> {
    let zero_copy = dmabuf.is_some();
    tracing::info!(
        encoder = %codec.config.name,
        backend = "ffmpeg",
        ?format.codec,
        bitrate,
        capture = if zero_copy { "DMA-BUF pending verification" } else { "CPU" },
        chroma444 = format.chroma444,
        ten_bit = format.ten_bit,
        "direct video encoder"
    );
    let metrics = Arc::new(EncoderMetrics {
        encoder: format!(
            "ffmpeg:{}{}{}{}{}",
            codec.config.name,
            if format.chroma444 { " 4:4:4" } else { "" },
            if format.ten_bit { " 10-bit" } else { "" },
            if zero_copy { " DMA-BUF zero-copy" } else { "" },
            match codec.config.preset {
                crate::protocol::EncoderPreset::Latency => String::new(),
                preset => format!(", {} preset", preset.label()),
            }
        ),
        pending: Mutex::default(),
        encode_us: std::sync::atomic::AtomicU64::new(0),
        totals: Mutex::default(),
        sizes: Mutex::default(),
    });
    let state = Arc::new(State {
        codec: Mutex::new(codec),
        keyframe: Default::default(),
        key_interval: std::sync::atomic::AtomicU32::new((fps / 4).max(1)),
        frame_timing: Default::default(),
        metrics: Some(metrics.clone()),
        reopen: Default::default(),
    });
    let pixel = if format.hdr() {
        "P010_10LE,colorimetry=bt2100-pq"
    } else if format.ten_bit {
        "P010_10LE,colorimetry=bt709"
    } else if format.chroma444 {
        "Y444,colorimetry=bt709"
    } else {
        "NV12,colorimetry=bt709"
    };
    // Planes and their rows: NV12/P010 luma + half-height interleaved
    // chroma, or Y444's three full planes.
    let planes: &[(usize, usize)] = if format.chroma444 {
        &[(0, 1), (1, 1), (2, 1)]
    } else {
        &[(0, 1), (1, 2)]
    };
    // One-frame leaky queue: a slow encoder always picks up the newest
    // capture. Rate-limit before converting so dropped frames cost nothing.
    // CPU capture then converts and scales in one multithreaded pass; DMA-BUF
    // capture leaves both to the encoder's GPU.
    let queue = "queue name=capture_queue max-size-buffers=1 max-size-bytes=0 max-size-time=0 leaky=downstream ! videorate drop-only=true";
    let description = if zero_copy {
        format!(
            "{source} ! {queue} ! video/x-raw(memory:DMABuf),framerate={fps}/1 ! appsink name=captured sync=false max-buffers=1 drop=false"
        )
    } else {
        format!(
            "{source} ! {queue} ! video/x-raw,framerate={fps}/1 ! videoconvertscale n-threads=0 ! video/x-raw,format={pixel},width={},height={},framerate={fps}/1 ! appsink name=captured sync=false max-buffers=1 drop=false",
            size.0, size.1
        )
    };
    let pipeline = Pipeline(
        gst::parse::launch(&description)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("not a capture pipeline"))?,
    );
    attach(&pipeline.0, state.clone());
    crate::pw_cursor::attach(&pipeline.0);
    crate::kms::attach(&pipeline.0);
    #[cfg(test)]
    if let Some(hook) = tests::PIPELINE_HOOK.lock().unwrap().as_ref() {
        hook(&pipeline.0);
    }
    let sink = pipeline
        .0
        .by_name("captured")
        .unwrap()
        .downcast::<AppSink>()
        .unwrap();
    let import = dmabuf.map(|(caps, path)| {
        sink.set_caps(Some(&caps));
        path
    });
    let hdr_source = if format.hdr() {
        Some(
            pipeline
                .0
                .by_name("hdr_source")
                .context("HDR source must expose hdr_source caps")?
                .static_pad("src")
                .context("missing HDR pad")?
                .downgrade(),
        )
    } else {
        None
    };
    // First frame encoded (Ok) or failed (Err), for HDR and DMA-BUF checks.
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    let mut ready_tx = Some(ready_tx);
    let mut group: Option<moq_net::group::Producer> = None;
    let mut frame_id = 0_u64;
    let mut encode_failures = 0_u32;
    // Frames submitted since (and including) the last keyframe.
    let mut since_key = u32::MAX;
    // When each pending frame was captured (its running-time timestamp).
    let mut captured: BTreeMap<u64, Instant> = BTreeMap::new();
    // Reuse the staging buffer for padded input and test overlays.
    let mut staging = Vec::new();
    // Static-scene refinement (G9); a frame waiting here ends a burst.
    let mut refiner = Refiner::new();
    let capture_queue = pipeline
        .0
        .by_name("capture_queue")
        .map(|queue| queue.downgrade());
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let mut process = || -> Result<()> {
                    let sample = sink.pull_sample()?;
                    let pulled = Instant::now();
                    // Age of the frame since the source timestamped it (live
                    // sources stamp capture time), so latency covers conversion.
                    let age = sample
                        .buffer()
                        .and_then(|buffer| buffer.pts())
                        .zip(sample.segment().and_then(|segment| {
                            segment.downcast_ref::<gst::ClockTime>().cloned()
                        }))
                        .and_then(|(pts, segment)| segment.to_running_time(pts))
                        .zip(sink.current_running_time())
                        .and_then(|(at, now)| now.checked_sub(at))
                        .map(|age| Duration::from_nanos(age.nseconds()))
                        .unwrap_or_default();
                    if let Some(pad) = &hdr_source {
                        let caps = pad
                            .upgrade()
                            .context("HDR source vanished")?
                            .current_caps()
                            .context("HDR source caps missing")?;
                        validate_hdr_raw(&gstreamer_video::VideoInfo::from_caps(&caps)?, true)?;
                    }
                    let dmabuf = import.as_ref().map(|path| {
                        dmabuf_frame(&sample).inspect_err(|_| path.failed(Instant::now()))
                    }).transpose()?;
                    let flash = crate::media::test_flash::white().filter(|_| !format.depth10());
                    staging.clear();
                    let mut packed = None;
                    if dmabuf.is_none() {
                        use gstreamer_video::prelude::*;
                        let info = gstreamer_video::VideoInfo::from_caps(
                            sample.caps().context("missing capture caps")?,
                        )?;
                        let buffer = sample.buffer().context("missing capture buffer")?;
                        let stride = size.0 as usize * if format.depth10() { 2 } else { 1 };
                        let height = size.1 as usize;
                        let meta = buffer.meta::<gstreamer_video::VideoMeta>();
                        let (offsets, strides) = match &meta {
                            Some(meta) => (meta.offset(), meta.stride()),
                            None => (info.offset(), info.stride()),
                        };
                        if flash.is_none()
                            && buffer.n_memory() == 1
                            && let Some(len) = packed_len(planes, stride, height, offsets, strides)
                            && let Ok(map) = buffer.map_readable()
                            && map.len() >= len
                        {
                            packed = Some((map, len));
                        } else {
                            let frame =
                                gstreamer_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)?;
                            for &(plane, divisor) in planes {
                                let rows = height / divisor;
                                let pitch = usize::try_from(frame.plane_stride()[plane])?;
                                ensure!(pitch >= stride, "invalid capture stride");
                                let bytes = frame.plane_data(plane as u32)?;
                                staging.reserve(rows * stride);
                                for row in 0..rows {
                                    staging.extend_from_slice(
                                        bytes
                                            .get(row * pitch..row * pitch + stride)
                                            .context("short capture plane")?,
                                    );
                                }
                            }
                            if let Some(white) = flash {
                                let luma = size.0 as usize * height;
                                staging[..luma].fill(if white { 235 } else { 16 });
                                staging[luma..].fill(128);
                            }
                        }
                    }
                    let raw = match &packed {
                        Some((map, len)) => &map[..*len],
                        None => staging.as_slice(),
                    };
                    let mut codec = state.codec.lock().unwrap();
                    if state.apply_bitrate(&mut codec) {
                        metrics.pending.lock().unwrap().clear();
                        captured.clear();
                    }
                    let unchanged = if Refiner::eligible(&codec.config) {
                        refiner.unchanged(&sample, raw, size.0 as usize)
                    } else {
                        refiner = Refiner::new();
                        false
                    };
                    // Refinement packets use exactly the same IDR check,
                    // accounting, framing and clock as ordinary captures.
                    let mut repeats = 0;
                    loop {
                        let start = Instant::now();
                        let prepare_us = if repeats == 0 {
                            start.duration_since(pulled).as_micros() as u64
                        } else {
                            0
                        };
                        frame_id = frame_id
                            .checked_add(1)
                            .context("encoder timestamp exhausted")?;
                        {
                            let mut pending = metrics.pending.lock().unwrap();
                            pending.insert(frame_id, start);
                            while pending.len() > 256 {
                                pending.pop_first();
                            }
                        }
                        captured.insert(frame_id, pulled.checked_sub(age).unwrap_or(pulled));
                        while captured.len() > 256 {
                            captured.pop_first();
                        }
                        let mut packets = Vec::new();
                        let force_key = state.keyframe.swap(false, Ordering::Relaxed)
                            || (repeats == 0 && since_key >= state.key_interval.load(Ordering::Relaxed));
                        since_key = since_key.saturating_add(1);
                        let submitted = match &dmabuf {
                            // The sample (and the compositor's buffer) stays
                            // alive until the GPU has finished reading it.
                            Some(dmabuf) => codec.submit_dmabuf(dmabuf, frame_id, force_key),
                            None => codec.submit_frame(raw, frame_id, force_key),
                        };
                        // The sample stays alive for a refinement burst below.
                        let encoded = submitted.and_then(|()| {
                            while let Some(packet) = codec.receive()? {
                                packets.push(packet);
                            }
                            Ok(())
                        });
                        if let Err(error) = encoded {
                            // An import or conversion failure before the first
                            // frame means DMA-BUF capture does not work here: let
                            // the caller fall back to CPU capture.
                            if zero_copy && ready_tx.is_some() {
                                return Err(error);
                            }
                            // A transient driver error must not end the session.
                            // Reopen the encoder so its next output is an IDR that
                            // starts a fresh group; persistent failure stays fatal.
                            encode_failures += 1;
                            crate::prometheus::host::encode_error();
                            if encode_failures > MAX_CONSECUTIVE_ENCODE_FAILURES
                                && let Some(path) = &import
                            {
                                path.failed(Instant::now());
                            }
                            ensure!(
                                encode_failures <= MAX_CONSECUTIVE_ENCODE_FAILURES,
                                "encoder failed {encode_failures} consecutive frames: {error:#}"
                            );
                            tracing::warn!(%error, encode_failures, "direct FFmpeg encode failed; reopening encoder");
                            *codec = Codec::new(codec.config.clone())?;
                            metrics.pending.lock().unwrap().clear();
                            if let Some(mut old) = group.take() {
                                let _ = old.finish();
                            }
                            return Ok(());
                        }
                        encode_failures = 0;
                        let refresh = codec.config.intra_refresh > 0;
                        let encoded = Instant::now();
                        for packet in packets {
                            let key = starts_group(format.codec, refresh, packet.key, &packet.bytes);
                            if key {
                                since_key = 1;
                            }
                            let elapsed = packet
                                .pts
                                .and_then(|pts| metrics.pending.lock().unwrap().remove(&pts))
                                .map(|at| at.elapsed());
                            let captured_at = packet.pts.and_then(|pts| captured.remove(&pts));
                            let capture = captured_at.map(|at| at.elapsed());
                            metrics.record_packet(packet.bytes.len(), key);
                            crate::prometheus::host::frame_encoded(
                                packet.bytes.len(),
                                key,
                                elapsed.map(|elapsed| elapsed.as_micros() as u64),
                            );
                            metrics.encode_us.store(
                                elapsed.map_or(0, |elapsed| elapsed.as_micros().max(1) as u64),
                                Ordering::Relaxed,
                            );
                            if let Some(elapsed) = elapsed {
                                let mut totals = metrics.totals.lock().unwrap();
                                totals.0 += prepare_us;
                                totals.1 += elapsed.as_micros() as u64;
                                totals.2 += 1;
                                totals.3 += capture.unwrap_or(elapsed).as_micros() as u64;
                            }
                            if key {
                                if let Some(mut old) = group.take() {
                                    let _ = old.finish();
                                }
                                group = Some(track.append_group()?);
                            }
                            if let Some(group) = &mut group {
                                let payload = match captured_at {
                                    Some(captured) if state.frame_timing.load(Ordering::Relaxed) => {
                                        crate::protocol::FrameTiming {
                                            capture_us: crate::protocol::clock_us(captured),
                                            encoded_us: crate::protocol::clock_us(encoded),
                                            sent_us: crate::protocol::clock_us(Instant::now()),
                                        }
                                        .prepend(&packet.bytes)
                                    }
                                    _ => bytes::Bytes::from(packet.bytes),
                                };
                                group.write_frame(
                                    crate::protocol::video_timestamp(
                                        captured_at.unwrap_or_else(Instant::now),
                                    ),
                                    payload,
                                )?;
                            }
                            if group.is_some()
                                && let Some(tx) = ready_tx.take()
                            {
                                let _ = tx.send(Ok(()));
                            }
                        }
                        // G9: the screen settled; encode the still frame again
                        // a few times so the encoder refines it with the bits
                        // an idle link would not use. A new capture ends it.
                        if (repeats == 0 && (ready_tx.is_some() || !refiner.due(unchanged, &codec.config)))
                            || repeats >= REFINE_FRAMES
                            || capture_queue
                                .as_ref()
                                .and_then(|queue| queue.upgrade())
                                .is_some_and(|queue| queue.property::<u32>("current-level-buffers") > 0)
                        {
                            break;
                        }
                        repeats += 1;
                    }
                    if repeats != 0 {
                        #[cfg(test)]
                        REFINED.fetch_add(u64::from(repeats), Ordering::Relaxed);
                        tracing::debug!(repeats, "refined the still frame");
                    }
                    Ok(())
                };
                process().map(|()| gst::FlowSuccess::Ok).map_err(|error| {
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Err(format!("{error:#}")));
                    }
                    tracing::error!(%error,"direct FFmpeg encode failed");
                    gst::FlowError::Error
                })
            })
            .build(),
    );
    pipeline.0.set_state(gst::State::Playing)?;
    if format.hdr() {
        ready_rx
            .recv_timeout(Duration::from_secs(3))
            .context("HDR capture/encoder did not produce verified output")?
            .map_err(|error| anyhow::anyhow!(error))?;
    } else if zero_copy {
        // Negotiation errors (no common DMA-BUF format) arrive on the bus;
        // import errors through the first frame. Never advertise an
        // unverified DMA-BUF path as active.
        let deadline = Instant::now() + DMABUF_VERIFY;
        loop {
            match ready_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(Ok(())) => break,
                Ok(Err(error)) => anyhow::bail!(error),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    anyhow::bail!("DMA-BUF capture stopped before its first frame")
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    pipeline.error()?;
                    if Instant::now() >= deadline {
                        anyhow::bail!("DMA-BUF capture timed out before the first encoded frame");
                    }
                }
            }
        }
        tracing::info!("DMA-BUF zero-copy capture active");
    }
    Ok(pipeline)
}

#[cfg(all(test, target_os = "linux"))]
mod encoder_tests {
    use super::*;

    #[test]
    fn auto_prefers_gpu_import_then_falls_back_to_cpu_upload() {
        use EncoderKind::*;
        let candidates = |kind, dmabuf, cpu, chroma444| {
            encoder_candidates(kind, dmabuf, cpu, chroma444)
                .into_iter()
                .map(|(kind, gpu)| (encoder_name(kind, VideoCodec::H264), gpu))
                .collect::<Vec<_>>()
        };
        let both = candidates(Auto, true, true, false);
        assert_eq!(
            both,
            [
                ("h264_nvenc".into(), true),
                ("h264_vaapi".into(), true),
                ("h264_nvenc".into(), false),
                ("h264_qsv".into(), false),
                ("h264_vaapi".into(), false),
                ("libx264".into(), false),
            ]
        );
        assert_eq!(candidates(Auto, false, true, false), both[2..]);
        assert_eq!(candidates(Auto, true, false, false), both[..2]);
        assert_eq!(candidates(Auto, true, false, true), both[..1]);
        assert_eq!(candidates(Qsv, true, true, false), both[3..4]);
        assert!(candidates(Software, true, false, false).is_empty());
    }

    #[test]
    fn cached_encoder_failure_allows_fallback_and_explicit_retry() -> Result<()> {
        let mut first = config("test_gpu", VideoCodec::H264.into(), 1);
        cached_open(&first, true, |probe| {
            assert!(probe);
            Ok(())
        })?;
        let failed: Result<()> = cached_open(&first, true, |probe| {
            assert!(!probe);
            anyhow::bail!("out of encoder sessions")
        });
        assert!(failed.is_err());
        let skipped: Result<()> = cached_open(&first, true, |_| panic!("still cooling down"));
        assert!(skipped.is_err());
        let second = Config {
            name: "test_fallback".into(),
            ..first.clone()
        };
        cached_open(&second, true, |probe| {
            assert!(probe);
            Ok(())
        })?;
        cached_open(&first, false, |probe| {
            assert!(probe);
            Ok(())
        })?;
        first.gpu_input = true;
        cached_open(&first, true, |probe| {
            assert!(probe);
            Ok(())
        })
    }

    #[test]
    fn import_retry_is_scoped_to_monitor_encoder_and_format() {
        let cfg = config("test_encoder", VideoCodec::H264.into(), 1);
        let path = ImportPath::new("pipewiresrc fd=9 path=99999", &cfg);
        let now = Instant::now();
        IMPORT_FAILURES
            .lock()
            .unwrap()
            .insert(path.clone(), now + Duration::from_secs(30));
        assert!(ImportPath::new("pipewiresrc fd=11 path=99999", &cfg).cooling_down(now));
        assert!(!ImportPath::new("pipewiresrc fd=9 path=99998", &cfg).cooling_down(now));
        assert!(
            !ImportPath {
                encoder: "test_other".into(),
                ..path.clone()
            }
            .cooling_down(now)
        );
        assert!(
            !ImportPath {
                ten_bit: true,
                ..path.clone()
            }
            .cooling_down(now)
        );
        assert!(!path.cooling_down(now + Duration::from_secs(30)));
    }

    #[test]
    fn packed_cpu_capture_respects_plane_offsets_and_padding() {
        let nv12 = [(0, 1), (1, 2)];
        assert_eq!(packed_len(&nv12, 4, 4, &[0, 16], &[4, 4]), Some(24));
        assert_eq!(packed_len(&nv12, 8, 4, &[0, 32], &[8, 8]), Some(48));
        assert_eq!(packed_len(&nv12, 4, 4, &[0, 20], &[4, 4]), None);
        assert_eq!(packed_len(&nv12, 4, 4, &[0, 16], &[4, 8]), None);
        assert_eq!(packed_len(&nv12, 4, 4, &[0, 16], &[-4, 4]), None);
        assert_eq!(
            packed_len(&[(0, 1), (1, 1), (2, 1)], 4, 4, &[0, 16, 32], &[4, 4, 4]),
            Some(48)
        );
    }

    #[test]
    fn static_refinement_only_starts_groups_at_independent_frames() {
        let h264 = VideoCodec::H264;
        assert!(!starts_group(h264, true, true, &[0, 0, 1, 0x41, 0x9a]));
        assert!(starts_group(h264, true, true, &[0, 0, 1, 0x65, 0x88]));
        assert!(!starts_group(h264, false, false, &[0, 0, 1, 0x41]));
        let mut cfg = Config {
            width: 3840,
            height: 2160,
            fps: 60,
            kbps: 8000,
            ..config("h264_nvenc", h264.into(), 1)
        };
        assert!(Refiner::eligible(&cfg));
        cfg.kbps = 30_000;
        assert!(!Refiner::eligible(&cfg));
        cfg.kbps = 8000;
        for name in ["h264_qsv", "h264_vaapi"] {
            cfg.name = name.to_owned();
            assert!(!Refiner::eligible(&cfg));
        }
    }
}
