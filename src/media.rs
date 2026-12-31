use crate::protocol::{DynamicRange, VideoCodec};
use anyhow::{Context, Result, ensure};
use futures_util::FutureExt;
#[cfg(not(windows))]
use gst::prelude::*;
#[cfg(not(windows))]
use gstreamer as gst;
#[cfg(not(windows))]
use gstreamer_app::{AppSink, AppSrc};
#[cfg(not(windows))]
#[path = "decoder.rs"]
mod decoder;
// Windows: the direct FFmpeg decoder without GStreamer.
#[cfg(windows)]
#[path = "media_direct.rs"]
mod direct;
#[cfg(windows)]
pub use direct::{AppSrc, Pipeline};
#[cfg(windows)]
mod decoder {
    /// TELEPORT_VIDEO_BACKEND=gstreamer selects GStreamer's decoders.
    pub fn select(_software: bool, _format: super::VideoFormat) -> anyhow::Result<&'static str> {
        anyhow::bail!("TELEPORT_VIDEO_BACKEND=gstreamer is not available on Windows; unset it")
    }
}
#[path = "ffmpeg_media.rs"]
mod ffmpeg_media;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(not(windows))]
pub struct Pipeline(pub gst::Pipeline);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoFormat {
    pub codec: VideoCodec,
    pub dynamic_range: DynamicRange,
    /// Full-resolution chroma (4:4:4), H.264/H.265 SDR only.
    pub chroma444: bool,
    /// Main 10 from 8-bit capture (BT.709), H.265/AV1 SDR without 4:4:4.
    pub ten_bit: bool,
}

impl From<VideoCodec> for VideoFormat {
    fn from(codec: VideoCodec) -> Self {
        Self {
            codec,
            ..Default::default()
        }
    }
}

impl VideoFormat {
    fn validate(self) -> Result<()> {
        ensure!(
            self.dynamic_range != DynamicRange::Hdr10 || self.codec == VideoCodec::H265,
            "HDR10 requires H.265 Main 10"
        );
        ensure!(
            !self.chroma444 || (self.codec.supports_444() && !self.hdr()),
            "4:4:4 needs H.264 or H.265 SDR"
        );
        ensure!(
            !self.ten_bit || (self.codec.supports_ten_bit() && !self.hdr() && !self.chroma444),
            "10-bit SDR needs H.265 or AV1 without 4:4:4"
        );
        Ok(())
    }
    /// The legacy GStreamer backend streams 4:2:0 8-bit H.264 and H.265 only
    /// (and HDR10).
    #[cfg(not(windows))]
    fn legacy_supported(self) -> Result<()> {
        ensure!(
            self.codec != VideoCodec::Av1 && !self.chroma444 && !self.ten_bit,
            "AV1, 4:4:4 and 10-bit SDR need the direct FFmpeg backend (unset TELEPORT_VIDEO_BACKEND)"
        );
        Ok(())
    }
    /// Ten bits per sample: HDR10 or 10-bit SDR.
    fn depth10(self) -> bool {
        self.hdr() || self.ten_bit
    }
    fn hdr(self) -> bool {
        self.dynamic_range == DynamicRange::Hdr10
    }
}
#[cfg(not(windows))]
impl Drop for Pipeline {
    fn drop(&mut self) {
        // A pipewiresrc stopped just after reaching PLAYING, before its
        // streaming thread first entered `create`, can deadlock the state
        // change: the thread then runs the `unlock_stop` that GstBaseSrc
        // deferred from PAUSED->PLAYING (`pending_unlock_stop`), clearing the
        // `flushing` flag our stop had just set, and waits in `create` for a
        // frame that never comes (going to PAUSED made the stream inactive)
        // while `set_state(Null)` waits for its stream lock. A capture
        // restart right after a session starts (privacy mode, a cursor or
        // monitor change) hits this when the host is busy. EOS is a flag
        // `unlock_stop` leaves alone, so `create` returns either way.
        // pipewiresrc only has a stream (and takes EOS) from READY on.
        for source in self.0.iterate_recurse().into_iter().flatten() {
            if source
                .factory()
                .is_some_and(|factory| factory.name() == "pipewiresrc")
                && source.current_state() != gst::State::Null
            {
                source.send_event(gst::event::Eos::new());
            }
        }
        let _ = self.0.set_state(gst::State::Null);
    }
}
#[cfg(not(windows))]
impl Pipeline {
    pub fn download_gpu_frames(&self) -> Result<()> {
        let state = ffmpeg_media::state(&self.0).context("missing direct video decoder")?;
        state.download_gpu_frames();
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn encoder_metrics(&self) -> Result<Arc<EncoderMetrics>> {
        if let Some(state) = ffmpeg_media::state(&self.0) {
            return state.metrics.clone().context("not a direct encoder");
        }
        let encoder = self
            .0
            .by_name("video_encoder")
            .context("no video encoder")?;
        let metrics = Arc::new(EncoderMetrics {
            encoder: encoder
                .factory()
                .context("encoder factory missing")?
                .name()
                .to_string(),
            pending: Mutex::default(),
            totals: Mutex::default(),
            sizes: Mutex::default(),
            encode_us: std::sync::atomic::AtomicU64::new(0),
        });
        let input = metrics.clone();
        encoder
            .static_pad("sink")
            .context("encoder sink missing")?
            .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                if let Some(pts) = buffer_running_time(pad, info) {
                    let mut pending = input.pending.lock().unwrap();
                    pending.insert(pts, Instant::now());
                    while pending.len() > 256 {
                        pending.pop_first();
                    }
                }
                gst::PadProbeReturn::Ok
            });
        let output = metrics.clone();
        encoder
            .static_pad("src")
            .context("encoder source missing")?
            .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                let elapsed = buffer_running_time(pad, info)
                    .and_then(|pts| output.pending.lock().unwrap().remove(&pts))
                    .map(|at| at.elapsed());
                if let Some(gst::PadProbeData::Buffer(buffer)) = &info.data {
                    crate::prometheus::host::frame_encoded(
                        buffer.size(),
                        !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT),
                        elapsed.map(|elapsed| elapsed.as_micros() as u64),
                    );
                }
                output.encode_us.store(
                    elapsed.map_or(0, |d| d.as_micros().max(1).min(u64::MAX as u128) as u64),
                    Ordering::Relaxed,
                );
                gst::PadProbeReturn::Ok
            });
        Ok(metrics)
    }
    pub fn set_audio_muted(&self, muted: bool) -> Result<()> {
        self.0
            .by_name("audio_volume")
            .context("not an audio decoder")?
            .set_property("mute", muted);
        Ok(())
    }
    #[cfg(target_os = "linux")]
    pub fn try_opening_rate(&self, kbps: u32) -> bool {
        ffmpeg_media::state(&self.0).is_some_and(|state| state.try_opening_rate(kbps))
    }
    #[cfg(target_os = "linux")]
    pub fn video_bitrate(&self) -> Result<u32> {
        if let Some(state) = ffmpeg_media::state(&self.0) {
            return Ok(state.bitrate());
        }
        let encoder = self
            .0
            .by_name("video_encoder")
            .context("not a video encoder")?;
        encoder
            .find_property("bitrate")
            .context("encoder has no bitrate control")?;
        // Every supported encoder's bitrate property is in decimal kbit/s.
        // This is the encoder target, not measured encoded/network throughput.
        Ok(encoder.property::<u32>("bitrate"))
    }

    /// Stamp every frame from now on with `protocol::FrameTiming` (the client
    /// declared it strips them). Direct FFmpeg only.
    #[cfg(target_os = "linux")]
    pub fn set_frame_timing(&self) {
        if let Some(state) = ffmpeg_media::state(&self.0) {
            state.set_frame_timing();
        }
    }

    /// Space periodic IDRs `frames` apart once the client requests keyframes
    /// itself. Direct FFmpeg only; the legacy encoder keeps its fixed GOP.
    /// Encoders with intra refresh send none (only requested IDRs).
    #[cfg(target_os = "linux")]
    pub fn set_key_interval(&self, frames: u32) {
        if let Some(state) = ffmpeg_media::state(&self.0) {
            state.set_key_interval(frames);
        }
    }

    /// The capture source's frame-rate ceiling in millihertz, when it states
    /// one: a PipeWire screencast negotiates `max-framerate`, which KWin sets
    /// to the monitor's refresh rate (whole hertz, rounded down: 179.96 Hz
    /// becomes 179) and never exceeds. The portal reports no refresh rate
    /// otherwise.
    #[cfg(target_os = "linux")]
    pub fn source_refresh_mhz(&self) -> Option<u32> {
        self.0
            .iterate_elements()
            .into_iter()
            .flatten()
            .filter(|element| {
                element
                    .factory()
                    .is_some_and(|factory| factory.name() == "pipewiresrc")
            })
            .find_map(|source| {
                let caps = source.static_pad("src")?.current_caps()?;
                let rate = caps
                    .structure(0)?
                    .get::<gst::Fraction>("max-framerate")
                    .ok()?;
                let mhz = i64::from(rate.numer()) * 1000 / i64::from(rate.denom()).max(1);
                u32::try_from(mhz).ok().filter(|&mhz| mhz >= 1000)
            })
    }

    /// Make the next captured frame an IDR that starts a new MoQ group.
    #[cfg(target_os = "linux")]
    pub fn request_keyframe(&self) -> Result<()> {
        if let Some(state) = ffmpeg_media::state(&self.0) {
            state.request_keyframe();
            return Ok(());
        }
        let encoder = self
            .0
            .by_name("video_encoder")
            .context("not a video encoder")?;
        let event = gstreamer_video::UpstreamForceKeyUnitEvent::builder()
            .all_headers(true)
            .build();
        ensure!(
            encoder
                .static_pad("src")
                .context("encoder has no src pad")?
                .send_event(event),
            "encoder rejected keyframe request"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub fn set_video_bitrate(&self, kbps: u32) -> Result<()> {
        if let Some(state) = ffmpeg_media::state(&self.0) {
            return state.set_bitrate(kbps);
        }
        ensure!(kbps > 0 && kbps <= 100_000, "invalid video bitrate");
        let encoder = self
            .0
            .by_name("video_encoder")
            .context("not a video encoder")?;
        let property = encoder
            .find_property("bitrate")
            .context("encoder has no bitrate control")?;
        ensure!(
            property.flags().contains(gst::PARAM_FLAG_MUTABLE_PLAYING),
            "encoder cannot change bitrate while playing"
        );
        encoder.set_property("bitrate", kbps);
        ensure!(
            self.video_bitrate()? == kbps,
            "encoder did not retain requested bitrate target"
        );
        Ok(())
    }

    pub fn error(&self) -> Result<()> {
        if let Some(message) = self
            .0
            .bus()
            .unwrap()
            .pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos])
        {
            match message.view() {
                gst::MessageView::Error(e) => {
                    anyhow::bail!("GStreamer: {} ({:?})", e.error(), e.debug())
                }
                _ => anyhow::bail!("capture/decoder reached end of stream"),
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn buffer_running_time(pad: &gst::Pad, info: &gst::PadProbeInfo<'_>) -> Option<u64> {
    let pts = info.buffer()?.pts()?;
    // Encoders can offset output PTS and announce that offset in their segment.
    // Compare the documented running-time mapping, never infer a numeric offset.
    let event = pad.sticky_event::<gst::event::Segment>(0)?;
    event
        .segment()
        .downcast_ref::<gst::ClockTime>()?
        .to_running_time(pts)
        .map(|time| time.nseconds())
}

#[cfg(target_os = "linux")]
pub struct EncoderMetrics {
    pub encoder: String,
    pending: Mutex<std::collections::BTreeMap<u64, Instant>>,
    pub encode_us: std::sync::atomic::AtomicU64,
    /// Whole-run sums: (capture copy-in µs, submit-to-packet µs, frames,
    /// capture-timestamp-to-packet µs).
    pub totals: Mutex<(u64, u64, u64, u64)>,
    /// Whole-run packet sizes, to compare keyframe bursts with the average.
    pub sizes: Mutex<PacketSizes>,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Default)]
pub struct PacketSizes {
    pub delta_frames: u64,
    pub delta_bytes: u64,
    pub keyframes: u64,
    pub key_bytes: u64,
    pub max_key_bytes: u64,
    pub max_delta_bytes: u64,
}

#[cfg(target_os = "linux")]
impl PacketSizes {
    pub fn total_bytes(&self) -> u64 {
        self.delta_bytes + self.key_bytes
    }
}

#[cfg(target_os = "linux")]
impl EncoderMetrics {
    pub fn record_packet(&self, bytes: usize, key: bool) {
        let bytes = bytes as u64;
        let mut sizes = self.sizes.lock().unwrap();
        if key {
            sizes.keyframes += 1;
            sizes.key_bytes += bytes;
            sizes.max_key_bytes = sizes.max_key_bytes.max(bytes);
        } else {
            sizes.delta_frames += 1;
            sizes.delta_bytes += bytes;
            sizes.max_delta_bytes = sizes.max_delta_bytes.max(bytes);
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for EncoderMetrics {
    /// One line per encoder lifetime, for comparing host-side cost across runs.
    fn drop(&mut self) {
        let (prepare, encode, frames, capture) = *self.totals.lock().unwrap();
        let sizes = *self.sizes.lock().unwrap();
        if let (Some(mean_prepare_us), Some(mean_encode_us), Some(mean_capture_us)) = (
            prepare.checked_div(frames),
            encode.checked_div(frames),
            capture.checked_div(frames),
        ) {
            tracing::info!(
                encoder = %self.encoder,
                frames,
                mean_prepare_us,
                mean_encode_us,
                mean_capture_us,
                delta_frames = sizes.delta_frames,
                delta_bytes = sizes.delta_bytes,
                max_delta_bytes = sizes.max_delta_bytes,
                keyframes = sizes.keyframes,
                key_bytes = sizes.key_bytes,
                max_key_bytes = sizes.max_key_bytes,
                "encoder summary"
            );
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Default, clap::ValueEnum)]
pub enum EncoderKind {
    #[default]
    Auto,
    Software,
    /// Intel Quick Sync (oneVPL); VA-API remains available as a fallback.
    #[value(alias = "quick-sync")]
    Qsv,
    Vaapi,
    Nvidia,
}

/// Encoder family plus its speed/quality preset (`--encoder-preset`). An
/// `EncoderKind` alone means the lowest-latency preset.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Default)]
pub struct EncoderChoice {
    pub kind: EncoderKind,
    pub preset: crate::protocol::EncoderPreset,
    /// Stamp frames with `protocol::FrameTiming` from the start (direct
    /// FFmpeg encoders; `Pipeline::set_frame_timing` turns it on later).
    pub frame_timing: bool,
}

#[cfg(target_os = "linux")]
impl From<EncoderKind> for EncoderChoice {
    fn from(kind: EncoderKind) -> Self {
        Self {
            kind,
            ..Default::default()
        }
    }
}

#[cfg(target_os = "linux")]
const AUTO_ENCODERS: &[EncoderKind] = &[EncoderKind::Nvidia, EncoderKind::Qsv, EncoderKind::Vaapi];

#[cfg(target_os = "linux")]
fn encoder_fragment(
    kind: EncoderKind,
    fps: u32,
    bitrate: u32,
    format: impl Into<VideoFormat>,
) -> String {
    let format = format.into();
    let codec = format.codec;
    let profile = if format.hdr() { "main-10" } else { "main" };
    let gop = (fps / 4).max(1);
    match (kind, codec) {
        (EncoderKind::Software, VideoCodec::H264) => format!(
            "x264enc name=video_encoder tune=zerolatency speed-preset=ultrafast bitrate={bitrate} key-int-max={gop} bframes=0 threads=4 ! video/x-h264,profile=constrained-baseline"
        ),
        (EncoderKind::Software, VideoCodec::H265) => format!(
            "x265enc name=video_encoder tune=zerolatency speed-preset=superfast bitrate={bitrate} key-int-max={gop} option-string=pools=4:frame-threads=2:log-level=error ! video/x-h265,profile={profile}"
        ),
        // GStreamer 1.26 QSV: low-latency sets AsyncDepth=1. CBR avoids
        // look-ahead, and zero B frames prevents frame reordering. The codecs
        // intentionally use different IDR intervals: AVC uses 0, HEVC uses 1
        // for every I-frame to be independently decodable across MoQ groups.
        (EncoderKind::Qsv, VideoCodec::H264) => format!(
            "qsvh264enc name=video_encoder bitrate={bitrate} gop-size={gop} idr-interval=0 b-frames=0 low-latency=true target-usage=7 rate-control=cbr"
        ),
        (EncoderKind::Qsv, VideoCodec::H265) => format!(
            "qsvh265enc name=video_encoder bitrate={bitrate} gop-size={gop} idr-interval=1 b-frames=0 low-latency=true target-usage=7 rate-control=cbr ! video/x-h265,profile={profile}"
        ),
        (EncoderKind::Vaapi, VideoCodec::H264) => format!(
            "vah264enc name=video_encoder bitrate={bitrate} key-int-max={gop} b-frames=0 rate-control=cbr"
        ),
        (EncoderKind::Vaapi, VideoCodec::H265) => format!(
            "vah265enc name=video_encoder bitrate={bitrate} key-int-max={gop} b-frames=0 rate-control=cbr"
        ),
        (EncoderKind::Nvidia, VideoCodec::H264) => format!(
            "nvh264enc name=video_encoder bitrate={bitrate} gop-size={gop} bframes=0 zerolatency=true rc-mode=cbr"
        ),
        (EncoderKind::Nvidia, VideoCodec::H265) => format!(
            "nvh265enc name=video_encoder bitrate={bitrate} gop-size={gop} bframes=0 zerolatency=true rc-mode=cbr"
        ),
        (EncoderKind::Auto, _) => unreachable!("auto must be resolved first"),
        (_, VideoCodec::Av1) => unreachable!("the legacy backend rejects AV1 first"),
    }
}

#[cfg(not(windows))]
fn parser(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "h264parse",
        VideoCodec::H265 => "h265parse",
        VideoCodec::Av1 => "av1parse",
    }
}

#[cfg(not(windows))]
fn compressed_caps(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "video/x-h264",
        VideoCodec::H265 => "video/x-h265",
        VideoCodec::Av1 => "video/x-av1",
    }
}

#[cfg(target_os = "linux")]
fn validate_hdr_encoded(caps: &gst::CapsRef) -> Result<()> {
    let s = caps.structure(0).context("missing HEVC caps")?;
    ensure!(
        s.name() == "video/x-h265" && s.get::<&str>("profile")? == "main-10",
        "HDR encoder did not negotiate HEVC Main 10"
    );
    ensure!(
        s.get::<u32>("bit-depth-luma")? == 10 && s.get::<u32>("bit-depth-chroma")? == 10,
        "HDR encoder did not produce 10-bit luma/chroma"
    );
    let color = s
        .get::<&str>("colorimetry")?
        .parse::<gstreamer_video::VideoColorimetry>()?;
    validate_hdr_color(&color, false)
}

#[cfg(not(windows))]
fn validate_hdr_color(color: &gstreamer_video::VideoColorimetry, rgb: bool) -> Result<()> {
    use gstreamer_video::{
        VideoColorMatrix, VideoColorPrimaries, VideoColorRange, VideoTransferFunction,
    };
    ensure!(
        color.transfer() == VideoTransferFunction::Smpte2084
            && color.primaries() == VideoColorPrimaries::Bt2020,
        "HDR requires explicit PQ transfer and BT.2020 primaries, got {color}"
    );
    ensure!(
        color.range()
            == if rgb {
                VideoColorRange::Range0_255
            } else {
                VideoColorRange::Range16_235
            },
        "incorrect HDR quantization range: {color}"
    );
    ensure!(
        color.matrix()
            == if rgb {
                VideoColorMatrix::Rgb
            } else {
                VideoColorMatrix::Bt2020
            },
        "incorrect HDR matrix: {color}"
    );
    Ok(())
}

#[cfg(not(windows))]
fn validate_hdr_raw(info: &gstreamer_video::VideoInfo, source: bool) -> Result<()> {
    let expected = if source {
        gstreamer_video::VideoFormat::Rgb10a2Le
    } else {
        gstreamer_video::VideoFormat::P01010le
    };
    ensure!(
        info.format() == expected && info.format_info().depth().first() == Some(&10),
        "HDR requires {expected:?} 10-bit pixels, got {:?}",
        info.format()
    );
    validate_hdr_color(&info.colorimetry(), source)?;
    ensure!(
        source || info.chroma_site() == gstreamer_video::VideoChromaSite::JPEG,
        "HDR P010 presentation requires centered/JPEG chroma"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn encoder_pixel_format(kind: EncoderKind, format: impl Into<VideoFormat>) -> &'static str {
    let format = format.into();
    let codec = format.codec;
    if format.hdr() {
        return if matches!(kind, EncoderKind::Software) {
            "I420_10LE"
        } else {
            "P010_10LE"
        };
    }
    if matches!((kind, codec), (EncoderKind::Software, VideoCodec::H265)) {
        "I420"
    } else {
        "NV12"
    }
}

#[cfg(target_os = "linux")]
fn select_encoder(
    kind: EncoderKind,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
    format: impl Into<VideoFormat>,
) -> Result<EncoderKind> {
    let format = format.into();
    format.validate()?;
    let codec = format.codec;
    if matches!(kind, EncoderKind::Software) {
        return Ok(kind);
    }
    let choices: &[EncoderKind] = if matches!(kind, EncoderKind::Auto) {
        // Prefer NVIDIA, then Intel QSV and generic AMD/Intel VA-API.
        // Every choice must produce an actual frame before being selected.
        AUTO_ENCODERS
    } else {
        std::slice::from_ref(&kind)
    };
    for &candidate in choices {
        // Probe real encoded output, not just plugin presence. Drivers/devices may
        // be unavailable even when a factory is registered. Never open capture here.
        let probe = || -> Result<()> {
            let pixels = encoder_pixel_format(candidate, format);
            let color = if format.hdr() {
                ",colorimetry=bt2100-pq"
            } else {
                ""
            };
            let description = format!(
                "videotestsrc num-buffers=3 ! video/x-raw,format={pixels}{color},width={width},height={height},framerate={fps}/1 ! {} ! {} ! appsink name=probe sync=false",
                encoder_fragment(candidate, fps, bitrate, format),
                parser(codec)
            );
            let pipeline = Pipeline(
                gst::parse::launch(&description)?
                    .downcast::<gst::Pipeline>()
                    .map_err(|_| anyhow::anyhow!("not a pipeline"))?,
            );
            let sink = pipeline
                .0
                .by_name("probe")
                .unwrap()
                .downcast::<AppSink>()
                .unwrap();
            pipeline.0.set_state(gst::State::Playing)?;
            let sample = sink.try_pull_sample(gst::ClockTime::from_seconds(3));
            // EOS is expected for this finite probe; only actual errors fail it.
            if let Some(message) = pipeline
                .0
                .bus()
                .context("missing probe bus")?
                .pop_filtered(&[gst::MessageType::Error])
                && let gst::MessageView::Error(error) = message.view()
            {
                anyhow::bail!("{} ({:?})", error.error(), error.debug());
            }
            ensure!(
                sample.is_some(),
                "hardware encoder produced no frame within 3 seconds"
            );
            if format.hdr() {
                validate_hdr_encoded(
                    sample
                        .as_ref()
                        .unwrap()
                        .caps()
                        .context("missing encoded caps")?,
                )?;
            }
            Ok(())
        };
        match probe() {
            Ok(()) => return Ok(candidate),
            Err(error) if matches!(kind, EncoderKind::Auto) => {
                tracing::info!(?candidate, %error, "hardware encoder unavailable; trying fallback")
            }
            Err(error) => {
                return Err(error.context(format!(
                    "requested {candidate:?} encoder failed; try --encoder software"
                )));
            }
        }
    }
    Ok(EncoderKind::Software)
}

#[cfg(target_os = "linux")]
pub fn encoder(
    source: &str,
    size: (u32, u32),
    fps: u32,
    bitrate: u32,
    mut track: moq_net::track::Producer,
    kind: impl Into<EncoderChoice>,
    video_format: impl Into<VideoFormat>,
) -> Result<Pipeline> {
    let video_format = video_format.into();
    video_format.validate()?;
    let kind = kind.into();
    if crate::ffmpeg::enabled()? {
        return ffmpeg_media::encoder(source, size, fps, bitrate, track, kind, video_format);
    }
    // The legacy GStreamer backend has no presets.
    video_format.legacy_supported()?;
    let kind = kind.kind;
    let codec = video_format.codec;
    let (width, height) = size;
    let kind = select_encoder(kind, width, height, fps, bitrate, video_format)?;
    tracing::info!(?kind, ?codec, bitrate, "video encoder");
    let fragment = encoder_fragment(kind, fps, bitrate, video_format);
    let format = encoder_pixel_format(kind, video_format);
    let color = if video_format.hdr() {
        ",colorimetry=bt2100-pq"
    } else {
        ""
    };
    let encoded_color = if video_format.hdr() {
        ",profile=main-10,colorimetry=bt2100-pq"
    } else {
        ""
    };
    let parser = parser(codec);
    let caps = compressed_caps(codec);
    let description = format!(
        "{source} ! queue max-size-buffers=2 max-size-bytes=0 max-size-time=0 leaky=downstream \
        ! videoconvert ! videoscale ! videorate drop-only=true \
        ! video/x-raw,format={format}{color},width={width},height={height},framerate={fps}/1 \
        ! {fragment} \
        ! {parser} config-interval=-1 ! {caps}{encoded_color},stream-format=byte-stream,alignment=au \
        ! appsink name=encoded sync=false max-buffers=2 drop=false"
    );
    let pipeline = Pipeline(
        gst::parse::launch(&description)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("not a pipeline"))?,
    );
    crate::pw_cursor::attach(&pipeline.0);
    crate::kms::attach(&pipeline.0);
    let sink = pipeline
        .0
        .by_name("encoded")
        .unwrap()
        .downcast::<AppSink>()
        .unwrap();
    let mut group: Option<moq_net::group::Producer> = None;
    let source_pad = if video_format.hdr() {
        Some(
            pipeline
                .0
                .by_name("hdr_source")
                .context("HDR source must provide an explicit hdr_source capsfilter")?
                .static_pad("src")
                .context("HDR source pad missing")?
                .downgrade(),
        )
    } else {
        None
    };
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let mut ready_tx = video_format.hdr().then_some(ready_tx);
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(source_pad) = &source_pad {
                    let validation = (|| -> Result<()> {
                        let source = source_pad.upgrade().context("HDR source disappeared")?;
                        let caps = source
                            .current_caps()
                            .context("HDR source has not negotiated caps")?;
                        validate_hdr_raw(&gstreamer_video::VideoInfo::from_caps(&caps)?, true)?;
                        validate_hdr_encoded(sample.caps().context("HDR output has no caps")?)
                    })();
                    if let Err(error) = validation {
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Err(format!("{error:#}")));
                        }
                        tracing::error!(%error, "rejecting invalid HDR capture/encode output");
                        return Err(gst::FlowError::Error);
                    }
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Ok(()));
                    }
                }
                let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                let map = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                if !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT) {
                    if let Some(mut old) = group.take() {
                        let _ = old.finish();
                    }
                    group = Some(track.append_group().map_err(|_| gst::FlowError::Error)?);
                }
                if let Some(group) = &mut group {
                    group
                        .write_frame(
                            moq_net::Timestamp::now(),
                            bytes::Bytes::copy_from_slice(map.as_slice()),
                        )
                        .map_err(|_| gst::FlowError::Error)?;
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    pipeline.0.set_state(gst::State::Playing)?;
    if video_format.hdr() {
        ready_rx
            .recv_timeout(Duration::from_secs(3))
            .context("HDR source/encoder produced no verified frame within 3 seconds")?
            .map_err(anyhow::Error::msg)?;
    }
    Ok(pipeline)
}

/// Metal holds this owner until command completion, including after a
/// decoder reset or a resolution change.
#[cfg(target_os = "macos")]
#[derive(Clone)]
pub enum NativeSurface {
    Sample(gst::Sample),
    VideoToolbox(Arc<crate::ffmpeg::GpuFrame>),
}

#[cfg(not(any(target_os = "macos", windows)))]
pub type NativeSurface = gst::Sample;
#[cfg(windows)]
pub enum NativeSurface {}

pub struct Image {
    pub decoded_at: Instant,
    /// Host stamps and receive/decode times, when the host sent them.
    pub latency: Option<crate::stats::FrameLatency>,
    pub decoder_recovery: u64,
    pub video_group: Option<u64>,
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub hdr: Option<HdrImage>,
    pub nv12: Option<Nv12Image>,
    /// Native decoder surface retained without mapping its video planes.
    pub surface: Option<NativeSurface>,
    /// Decoded CUDA or VA-API frame for GL presentation.
    pub gpu: Option<crate::ffmpeg::GpuFrame>,
}

/// CPU-mappable NV12 planes for an accelerated SDL YUV texture. This avoids
/// CPU RGB conversion, but is not a zero-copy GPU surface import.
pub struct Nv12Image {
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
    pub y_stride: usize,
    pub uv_stride: usize,
}

#[cfg(not(windows))]
impl Nv12Image {
    fn copy_planes(
        width: u32,
        height: u32,
        y: &[u8],
        uv: &[u8],
        y_stride: i32,
        uv_stride: i32,
    ) -> Result<Self> {
        crate::protocol::validate_video_size(width, height)?;
        ensure!(
            width.is_multiple_of(2) && height.is_multiple_of(2),
            "NV12 dimensions must be even"
        );
        ensure!(y_stride > 0 && uv_stride > 0, "invalid NV12 plane stride");
        let checked_plane = |plane: &[u8], stride: usize, rows: usize| -> Result<usize> {
            ensure!(stride >= width as usize, "NV12 stride shorter than row");
            let length = stride
                .checked_mul(rows - 1)
                .and_then(|n| n.checked_add(width as usize))
                .context("NV12 plane length overflow")?;
            ensure!(length <= plane.len(), "truncated NV12 plane");
            Ok(length)
        };
        let y_length = checked_plane(y, y_stride as usize, height as usize)?;
        let uv_length = checked_plane(uv, uv_stride as usize, height as usize / 2)?;
        Ok(Self {
            y: y[..y_length].to_vec(),
            uv: uv[..uv_length].to_vec(),
            y_stride: y_stride as usize,
            uv_stride: uv_stride as usize,
        })
    }
}

pub struct HdrImage {
    pub y: Vec<u8>,
    pub uv: Vec<u8>,
    pub y_stride: usize,
    pub uv_stride: usize,
}
pub type LatestImage = Arc<Mutex<Option<Image>>>;

/// Called (from decoder threads) after a new frame is stored, so a client
/// render loop can block until there is something to present instead of
/// polling. Set once per process by the windowed client.
static PRESENTER_WAKE: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

pub fn set_presenter_wake(wake: fn()) {
    let _ = PRESENTER_WAKE.set(wake);
}

pub fn wake_presenter() {
    if let Some(wake) = PRESENTER_WAKE.get() {
        wake();
    }
}

/// Host `--flash-on-input` (test source only): every captured frame is
/// painted black or white, switching on each key or mouse-button press, so a
/// photodiode or camera can time input→photon (docs/performance.md).
#[cfg(target_os = "linux")]
pub mod test_flash {
    use std::sync::atomic::{AtomicU8, Ordering};

    /// 0 off, 1 black, 2 white.
    static STATE: AtomicU8 = AtomicU8::new(0);

    pub fn enable() {
        let _ = STATE.compare_exchange(0, 1, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Switches black↔white; nothing when disabled.
    pub fn toggle() {
        let _ = STATE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |state| {
            (state != 0).then_some(3 - state)
        });
    }

    /// `Some(white)` when enabled.
    pub fn white() -> Option<bool> {
        match STATE.load(Ordering::Relaxed) {
            0 => None,
            state => Some(state == 2),
        }
    }
}

#[cfg(not(windows))]
fn add_video_reference(buffer: &mut gst::BufferRef, key: u64) {
    static REFERENCE: std::sync::OnceLock<gst::Caps> = std::sync::OnceLock::new();
    let reference =
        REFERENCE.get_or_init(|| gst::Caps::new_empty_simple("timestamp/x-teleport-receive"));
    gst::ReferenceTimestampMeta::add(
        buffer,
        reference,
        gst::ClockTime::from_nseconds(key),
        gst::ClockTime::NONE,
    );
}

#[cfg(not(windows))]
fn stamp_video_buffer(buffer: &mut gst::BufferRef, key: u64) {
    buffer.set_pts(gst::ClockTime::from_nseconds(key));
    // Presentation timestamps may be rewritten by parsers/decoders. Keep the
    // exact receive-ledger identity separately, in metadata copied per frame.
    add_video_reference(buffer, key);
}

#[cfg(not(windows))]
fn video_reference(buffer: &gst::BufferRef) -> Option<u64> {
    buffer
        .iter_meta::<gst::ReferenceTimestampMeta>()
        .find(|meta| {
            meta.reference()
                .structure(0)
                .is_some_and(|s| s.name() == "timestamp/x-teleport-receive")
        })
        .map(|meta| meta.timestamp().nseconds())
}

/// Call before opening QUIC: bounded hardware probes must not delay heartbeats.
pub fn prepare_decoder(force_software: bool, format: impl Into<VideoFormat>) -> Result<()> {
    if crate::ffmpeg::enabled()? {
        return ffmpeg_media::select_decoder(force_software, format.into()).map(|_| ());
    }
    decoder::select(force_software, format.into()).map(|_| ())
}

/// This client's hardware decoder for `format` (probed and cached like
/// `prepare_decoder`); `None` when only software decodes it here.
pub fn hardware_decoder(format: impl Into<VideoFormat>) -> Result<Option<String>> {
    let format = format.into();
    let name = if crate::ffmpeg::enabled()? {
        ffmpeg_media::select_decoder(false, format)?
    } else {
        decoder::select(false, format)?.to_owned()
    };
    Ok((name != "software" && !name.starts_with("avdec_")).then_some(name))
}

/// Codecs this host encodes in hardware with `kind` (8-bit; probed once per
/// process), AV1 included. Blocks for up to a few seconds on the first call.
#[cfg(target_os = "linux")]
pub fn hardware_codecs(kind: EncoderKind) -> Vec<VideoCodec> {
    VideoCodec::ALL
        .into_iter()
        .filter(|&codec| hardware_encoder(kind, codec.into()))
        .collect()
}

/// Codecs this host encodes 4:4:4 in hardware with `kind` (probed once per
/// process).
#[cfg(target_os = "linux")]
pub fn hardware_444_codecs(kind: EncoderKind) -> Vec<VideoCodec> {
    if !crate::ffmpeg::enabled().unwrap_or(false) {
        return Vec::new();
    }
    [VideoCodec::H264, VideoCodec::H265]
        .into_iter()
        .filter(|&codec| {
            hardware_encoder(
                kind,
                VideoFormat {
                    codec,
                    chroma444: true,
                    ..Default::default()
                },
            )
        })
        .collect()
}

/// Codecs this host encodes as Main 10 SDR in hardware with `kind` (probed
/// once per process).
#[cfg(target_os = "linux")]
pub fn hardware_ten_bit_codecs(kind: EncoderKind) -> Vec<VideoCodec> {
    if !crate::ffmpeg::enabled().unwrap_or(false) {
        return Vec::new();
    }
    [VideoCodec::H265, VideoCodec::Av1]
        .into_iter()
        .filter(|&codec| {
            hardware_encoder(
                kind,
                VideoFormat {
                    codec,
                    ten_bit: true,
                    ..Default::default()
                },
            )
        })
        .collect()
}

/// Probe (or reuse) every hardware encoder format and log one summary line:
/// the encoder per 8-bit codec ("software" when none) and the codecs with
/// 4:4:4 and 10-bit hardware encoding. Per-format details are at debug.
#[cfg(target_os = "linux")]
pub fn log_hardware_encoders(kind: EncoderKind) {
    let direct = crate::ffmpeg::enabled().unwrap_or(false);
    let encoders = VideoCodec::ALL
        .into_iter()
        .map(|codec| {
            let name = if direct {
                ffmpeg_media::hardware_encoder(kind, codec.into())
            } else {
                hardware_encoder(kind, codec.into()).then(|| "hardware".to_owned())
            };
            format!("{codec:?}={}", name.as_deref().unwrap_or("software"))
        })
        .collect::<Vec<_>>()
        .join(" ");
    let chroma444 = hardware_444_codecs(kind);
    let ten_bit = hardware_ten_bit_codecs(kind);
    tracing::info!(?kind, %encoders, ?chroma444, ?ten_bit, "hardware encoder probe");
}

/// Software AV1 fallback. The host checks verified hardware separately.
/// Compiled driver wrappers alone do not establish that a GPU can encode.
#[cfg(target_os = "linux")]
pub fn av1_available() -> bool {
    crate::ffmpeg::enabled().unwrap_or(false) && crate::ffmpeg::available(true, "libsvtav1")
}

#[cfg(target_os = "linux")]
fn hardware_encoder(kind: EncoderKind, format: VideoFormat) -> bool {
    let codec = format.codec;
    match crate::ffmpeg::enabled() {
        Ok(true) => ffmpeg_media::hardware_encoder(kind, format).is_some(),
        Ok(false) if format.legacy_supported().is_err() => false,
        Ok(false) => matches!(
            select_encoder(kind, 1280, 720, 60, 8000, codec),
            Ok(EncoderKind::Nvidia | EncoderKind::Qsv | EncoderKind::Vaapi)
        ),
        Err(_) => false,
    }
}

pub fn decoder_with_stats(
    force_software: bool,
    stats: Arc<crate::stats::StreamStats>,
    format: impl Into<VideoFormat>,
) -> Result<(Pipeline, AppSrc, LatestImage)> {
    decoder_with_stats_output(force_software, stats, format, false)
}

pub fn decoder_with_stats_output(
    force_software: bool,
    stats: Arc<crate::stats::StreamStats>,
    format: impl Into<VideoFormat>,
    prefer_nv12: bool,
) -> Result<(Pipeline, AppSrc, LatestImage)> {
    decoder_with_stats_presentation(force_software, stats, format.into(), prefer_nv12, false)
}

/// Decoder whose output stays on the GPU for zero-copy presentation
/// (`Image::gpu`), decoded by `gpu_decoder` (the presenter's own GPU: "cuda"
/// or "vaapi@<render node>"). Falls back to NV12 frames when that decoder is
/// unavailable (or the stream is HDR), so callers must handle both.
pub fn decoder_with_gpu_frames(
    stats: Arc<crate::stats::StreamStats>,
    format: VideoFormat,
    gpu_decoder: &str,
) -> Result<(Pipeline, AppSrc, LatestImage)> {
    format.validate()?;
    ensure!(
        crate::ffmpeg::enabled()?,
        "GPU-resident frames need the direct FFmpeg backend"
    );
    ffmpeg_media::decoder(false, stats, format, true, false, Some(gpu_decoder))
}

pub fn decoder_with_stats_presentation(
    force_software: bool,
    stats: Arc<crate::stats::StreamStats>,
    format: VideoFormat,
    prefer_nv12: bool,
    native_surface: bool,
) -> Result<(Pipeline, AppSrc, LatestImage)> {
    format.validate()?;
    if crate::ffmpeg::enabled()? {
        return ffmpeg_media::decoder(
            force_software,
            stats,
            format,
            prefer_nv12,
            native_surface,
            None,
        );
    }
    gstreamer_decoder(force_software, stats, format, prefer_nv12, native_surface)
}

#[cfg(windows)]
fn gstreamer_decoder(
    force_software: bool,
    _stats: Arc<crate::stats::StreamStats>,
    format: VideoFormat,
    _prefer_nv12: bool,
    _native_surface: bool,
) -> Result<(Pipeline, AppSrc, LatestImage)> {
    decoder::select(force_software, format)?;
    unreachable!("there is no GStreamer decoder on Windows")
}

/// TELEPORT_VIDEO_BACKEND=gstreamer: the legacy GStreamer decoders.
#[cfg(not(windows))]
fn gstreamer_decoder(
    force_software: bool,
    stats: Arc<crate::stats::StreamStats>,
    format: VideoFormat,
    prefer_nv12: bool,
    native_surface: bool,
) -> Result<(Pipeline, AppSrc, LatestImage)> {
    ensure!(
        !native_surface || (cfg!(target_os = "macos") && !force_software && !format.hdr()),
        "native surfaces currently require macOS hardware decoding and SDR"
    );
    let codec = format.codec;
    let decoder = decoder::select(force_software, format)?;
    ensure!(
        !native_surface || decoder == "vtdec_hw",
        "native Metal video requires VideoToolbox hardware decoding; unset TELEPORT_MAC_GPU_VIDEO to use the compatible renderer"
    );
    *stats.decoder.lock().unwrap() = decoder.to_owned();
    tracing::info!(decoder, ?codec, "video decoder");
    let caps = compressed_caps(codec);
    let fragment = decoder::fragment(decoder, codec);
    let nv12_output = cfg!(target_os = "linux") && prefer_nv12 && !format.hdr();
    let conversion = if native_surface {
        "video/x-raw,format=NV12,colorimetry=bt709,width=[2,7680],height=[2,8192]"
    } else {
        decoder::output_fragment_for(format, nv12_output)
    };
    let pipeline = Pipeline(gst::parse::launch(&format!(
        "appsrc name=in is-live=true format=time do-timestamp=true max-bytes=8388608 block=false \
        caps={caps},stream-format=byte-stream,alignment=au \
        ! {fragment} ! {conversion} \
        ! appsink name=frames sync=false max-buffers=1 drop=true"
    ))?.downcast::<gst::Pipeline>().map_err(|_| anyhow::anyhow!("not a pipeline"))?);
    let source = pipeline
        .0
        .by_name("in")
        .unwrap()
        .downcast::<AppSrc>()
        .unwrap();
    let sink = pipeline
        .0
        .by_name("frames")
        .unwrap()
        .downcast::<AppSink>()
        .unwrap();
    let entered_stats = stats.clone();
    source
        .static_pad("src")
        .context("missing decoder input pad")?
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(key) = info.buffer().and_then(|buffer| video_reference(buffer)) {
                entered_stats.decoder_entered(key);
            }
            gst::PadProbeReturn::Ok
        });
    instrument_decoder_output(&pipeline.0, stats.clone())?;
    let image: LatestImage = Arc::new(Mutex::new(None));
    let latest = image.clone();
    let hdr_pipeline = format.hdr().then(|| pipeline.0.downgrade());
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(weak) = &hdr_pipeline {
                    let pipeline = weak.upgrade().ok_or(gst::FlowError::Error)?;
                    decoder::verify_hdr_decoder_output(&pipeline)
                        .map_err(|_| gst::FlowError::Error)?;
                }
                let key = sample.buffer().and_then(|buffer| {
                    video_reference(buffer).or_else(|| buffer.pts().map(|pts| pts.nseconds()))
                });
                // Do not present seconds-old output even if a driver holds frames
                // internally. Receive-side recovery will resume at a fresh GOP.
                if key
                    .and_then(|key| stats.frame_age(key))
                    .is_some_and(|age| age > Duration::from_millis(250))
                {
                    stats.decoded(key);
                    stats.stale_frames.fetch_add(1, Ordering::Relaxed);
                    return Ok(gst::FlowSuccess::Ok);
                }
                let info = gstreamer_video::VideoInfo::from_caps(
                    sample.caps().ok_or(gst::FlowError::Error)?,
                )
                .map_err(|_| gst::FlowError::Error)?;
                crate::protocol::validate_video_size(info.width(), info.height())
                    .map_err(|_| gst::FlowError::Error)?;
                if format.hdr() {
                    validate_hdr_raw(&info, false).map_err(|_| gst::FlowError::Error)?;
                }
                if native_surface {
                    // Keep the decoder buffer (and its CVPixelBuffer owner) alive.
                    // Never VideoFrame-map, lock, convert or copy these pixels.
                    #[cfg(target_os = "macos")]
                    let sample = NativeSurface::Sample(sample);
                    let (video_group, latency) = stats.decoded_with_latency(key);
                    let mut latest = latest.lock().unwrap();
                    if latest.is_some() {
                        stats.overwritten_frames.fetch_add(1, Ordering::Relaxed);
                    }
                    *latest = Some(Image {
                        decoded_at: Instant::now(),
                        latency,
                        decoder_recovery: stats.decoder_recoveries.load(Ordering::Relaxed),
                        video_group,
                        data: Vec::new(),
                        width: info.width(),
                        height: info.height(),
                        stride: 0,
                        hdr: None,
                        nv12: None,
                        surface: Some(sample),
                        gpu: None,
                    });
                    if video_group.is_some() {
                        stats.ready_frames.fetch_add(1, Ordering::Relaxed);
                    }
                    drop(latest);
                    wake_presenter();
                    return Ok(gst::FlowSuccess::Ok);
                }
                let frame = gstreamer_video::VideoFrameRef::from_buffer_ref_readable(
                    sample.buffer().ok_or(gst::FlowError::Error)?,
                    &info,
                )
                .map_err(|_| gst::FlowError::Error)?;
                use gstreamer_video::prelude::*;
                let nv12 = if nv12_output {
                    if info.format() != gstreamer_video::VideoFormat::Nv12
                        || info.colorimetry()
                            != "bt709"
                                .parse::<gstreamer_video::VideoColorimetry>()
                                .unwrap()
                    {
                        return Err(gst::FlowError::Error);
                    }
                    Some(
                        Nv12Image::copy_planes(
                            info.width(),
                            info.height(),
                            frame.plane_data(0).map_err(|_| gst::FlowError::Error)?,
                            frame.plane_data(1).map_err(|_| gst::FlowError::Error)?,
                            frame.plane_stride()[0],
                            frame.plane_stride()[1],
                        )
                        .map_err(|_| gst::FlowError::Error)?,
                    )
                } else {
                    None
                };
                let (data, hdr) = if nv12_output {
                    (Vec::new(), None)
                } else if format.hdr() {
                    let strides = frame.plane_stride();
                    if strides[0] <= 0 || strides[1] <= 0 {
                        return Err(gst::FlowError::Error);
                    }
                    (
                        Vec::new(),
                        Some(HdrImage {
                            y: frame
                                .plane_data(0)
                                .map_err(|_| gst::FlowError::Error)?
                                .to_vec(),
                            uv: frame
                                .plane_data(1)
                                .map_err(|_| gst::FlowError::Error)?
                                .to_vec(),
                            y_stride: strides[0] as usize,
                            uv_stride: strides[1] as usize,
                        }),
                    )
                } else {
                    (
                        frame
                            .plane_data(0)
                            .map_err(|_| gst::FlowError::Error)?
                            .to_vec(),
                        None,
                    )
                };
                let stale_after_copy = key
                    .and_then(|key| stats.frame_age(key))
                    .is_some_and(|age| age > Duration::from_millis(250));
                let (video_group, latency) = stats.decoded_with_latency(key);
                if stale_after_copy {
                    stats.stale_frames.fetch_add(1, Ordering::Relaxed);
                    return Ok(gst::FlowSuccess::Ok);
                }
                let mut latest = latest.lock().unwrap();
                if latest.is_some() {
                    stats.overwritten_frames.fetch_add(1, Ordering::Relaxed);
                }
                *latest = Some(Image {
                    surface: None,
                    gpu: None,
                    hdr,
                    nv12,
                    decoded_at: Instant::now(),
                    latency,
                    decoder_recovery: stats.decoder_recoveries.load(Ordering::Relaxed),
                    video_group,
                    data,
                    width: info.width(),
                    height: info.height(),
                    stride: frame.plane_stride()[0] as usize,
                });
                if video_group.is_some() {
                    stats.ready_frames.fetch_add(1, Ordering::Relaxed);
                }
                drop(latest);
                wake_presenter();
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    pipeline.0.set_state(gst::State::Playing)?;
    Ok((pipeline, source, image))
}

#[cfg(test)]
mod native_surface_tests {
    use super::*;

    #[test]
    fn unsupported_native_modes_fail_before_starting_a_pipeline() {
        // This needs neither GStreamer initialization nor a graphics context.
        for (software, range) in [(true, DynamicRange::Sdr), (false, DynamicRange::Hdr10)] {
            let result = decoder_with_stats_presentation(
                software,
                Arc::default(),
                VideoFormat {
                    codec: VideoCodec::H265,
                    dynamic_range: range,
                    chroma444: false,
                    ten_bit: false,
                },
                false,
                true,
            );
            assert!(result.is_err());
        }
        if !cfg!(target_os = "macos") {
            assert!(
                decoder_with_stats_presentation(
                    false,
                    Arc::default(),
                    VideoCodec::H264.into(),
                    false,
                    true,
                )
                .is_err()
            );
        }
    }
}

pub async fn receive_video_with_stats(
    track: moq_net::track::Subscriber,
    source: AppSrc,
    events: tokio::sync::mpsc::Sender<crate::protocol::Event>,
    stats: Arc<crate::stats::StreamStats>,
    keyframe_requests: bool,
    network_feedback: bool,
) -> Result<()> {
    let dropped = Arc::new(AtomicU32::new(0));
    let keyframes = keyframe_requests.then(|| events.clone());
    let meter = network_feedback.then(|| {
        Arc::new(Mutex::new(crate::congestion::DelayMeter::new(
            Instant::now(),
        )))
    });
    let network = async {
        let Some(meter) = &meter else {
            return std::future::pending().await;
        };
        let mut interval = tokio::time::interval(crate::congestion::FEEDBACK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let (delay_ms, received_kbps) = meter.lock().unwrap().report(Instant::now());
            stats
                .queue_delay_ms
                .store(delay_ms.map_or(u64::MAX, u64::from), Ordering::Relaxed);
            let _ = events.try_send(crate::protocol::Event::NetworkFeedback {
                delay_ms,
                received_kbps,
            });
        }
    };
    let monitor = async {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut previous_recoveries = stats.decoder_recoveries.load(Ordering::Relaxed);
        loop {
            interval.tick().await;
            let mut queue_ms = queued_ms(&source);
            let recoveries = stats.decoder_recoveries.load(Ordering::Relaxed);
            if recoveries != previous_recoveries {
                // A reset emptied the queue, but must not conceal overload from
                // the host's adaptive bitrate controller at its next sample.
                queue_ms = queue_ms.max(MAX_DECODE_BACKLOG_AGE.as_millis() as u32);
            }
            previous_recoveries = recoveries;
            let dropped_groups = dropped.swap(0, Ordering::Relaxed);
            stats
                .decoder_queue_bytes
                .store(source.current_level_bytes(), Ordering::Relaxed);
            let _ = events.try_send(crate::protocol::Event::Feedback {
                queue_ms,
                dropped_groups,
            });
        }
    };
    // Keep the read future alive across feedback ticks. Cancelling read_frame in
    // the middle of a GOP would lose a partially-read H.264 access unit.
    tokio::select! {
        result = receive_video_inner(track, source.clone(), dropped.clone(), stats.clone(), keyframes, meter.clone()) => result,
        () = monitor => unreachable!(),
        () = network => unreachable!(),
    }
}

const MAX_DECODE_BACKLOG_AGE: Duration = Duration::from_millis(150);
/// Queued frames that count as a backlog: 12, or 200 ms of frames above 60 FPS
/// (12 frames would be only 67 ms at 180 FPS, so a small burst would discard
/// the group).
const MAX_DECODE_BACKLOG_FRAMES: u64 = 12;

fn max_backlog_frames(stats: &crate::stats::StreamStats) -> u64 {
    MAX_DECODE_BACKLOG_FRAMES.max(stats.stream_fps.load(Ordering::Relaxed) / 5)
}
const MAX_DECODE_BACKLOG_BYTES: u64 = 8 * 1024 * 1024;
const VA_STARTUP_GRACE: Duration = Duration::from_millis(750);

fn va_starting(decoder: &str, started: Instant, frames: u64, bytes: u64) -> bool {
    linux_software_fallback(decoder).is_some()
        && started.elapsed() < VA_STARTUP_GRACE
        && frames < 60
        && bytes < MAX_DECODE_BACKLOG_BYTES
}

#[cfg(not(windows))]
fn instrument_decoder_output(
    pipeline: &gst::Pipeline,
    stats: Arc<crate::stats::StreamStats>,
) -> Result<()> {
    pipeline
        .by_name("video_decoder")
        .context("missing decoder")?
        .static_pad("src")
        .context("missing decoder output pad")?
        .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(key) = info.buffer().and_then(|buffer| video_reference(buffer)) {
                stats.decoder_output(key);
            }
            gst::PadProbeReturn::Ok
        });
    Ok(())
}

fn linux_software_fallback(decoder: &str) -> Option<&'static str> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    match decoder {
        "vah264dec" | "qsvh264dec" => Some("avdec_h264"),
        "vah265dec" | "qsvh265dec" => Some("avdec_h265"),
        "vaapi" | "qsv" => Some("software"),
        name if name.starts_with("vaapi@") => Some("software"),
        _ => None,
    }
}

/// Called with the entire pipeline stopped at Ready. Preserve source, parser,
/// raw caps (including HDR precision), conversion and sink callbacks. Resume
/// only with a fresh GOP; replacing a decoder mid-GOP would lose references.
#[cfg(not(windows))]
fn replace_decoder(
    pipeline: &gst::Pipeline,
    replacement: &str,
    stats: Arc<crate::stats::StreamStats>,
) -> Result<()> {
    if let Some(state) = ffmpeg_media::state(pipeline) {
        let label = state.software_decoder()?;
        *stats.decoder.lock().unwrap() = label;
        return Ok(());
    }
    let old = pipeline
        .by_name("video_decoder")
        .context("missing decoder")?;
    let sink = old.static_pad("sink").context("decoder sink missing")?;
    let src = old.static_pad("src").context("decoder src missing")?;
    let upstream = sink.peer().context("decoder input disconnected")?;
    let downstream = src.peer().context("decoder output disconnected")?;
    let next = gst::ElementFactory::make(replacement)
        .name("video_decoder")
        .property("max-threads", 2_i32)
        .build()?;
    old.set_state(gst::State::Null)?;
    upstream.unlink(&sink)?;
    src.unlink(&downstream)?;
    pipeline.remove(&old)?;
    pipeline.add(&next)?;
    upstream.link(
        &next
            .static_pad("sink")
            .context("replacement sink missing")?,
    )?;
    next.static_pad("src")
        .context("replacement src missing")?
        .link(&downstream)?;
    instrument_decoder_output(pipeline, stats.clone())?;
    *stats.decoder.lock().unwrap() = replacement.to_owned();
    Ok(())
}

#[derive(Default)]
struct RecoveryBudget {
    recent: std::collections::VecDeque<Instant>,
    fresh_frames: u64,
    without_progress: u32,
}

impl RecoveryBudget {
    fn replacement(&self, backend: &str, decode_failed: bool) -> Option<&'static str> {
        // These hardware decoders get the same escape from repeated hard
        // errors, but never downgrade them for network bursts alone.
        if matches!(backend, "cuda" | "videotoolbox" | "d3d11va" | "dxva2")
            && decode_failed
            && self.without_progress >= 3
        {
            return Some("software");
        }
        if self.recent.len() >= 3 || self.without_progress >= 3 {
            return linux_software_fallback(backend);
        }
        None
    }

    fn attempt(&mut self, fresh_frames: u64, now: Instant) -> Result<()> {
        while self
            .recent
            .front()
            .is_some_and(|at| now.duration_since(*at) > Duration::from_secs(5))
        {
            self.recent.pop_front();
        }
        if fresh_frames != self.fresh_frames {
            self.without_progress = 0;
            self.fresh_frames = fresh_frames;
        }
        // Rapid recoveries with decoded progress between them are what a burst
        // after a network stall looks like. Each recovery already discards the
        // backlog, so delay cannot accumulate; they feed the software fallback
        // and the host's bitrate controller instead of ending the session.
        // Only a decoder that never produces fresh frames is fatal.
        ensure!(
            self.without_progress < 5,
            "decoder repeatedly exceeded latency budget; reduce resolution/FPS, try H.265, or use --software-decoder"
        );
        if self.recent.len() >= 5 {
            tracing::warn!(
                recent = self.recent.len(),
                "frequent decoder recoveries; video will stutter until bitrate or load drops"
            );
        }
        self.recent.push_back(now);
        self.without_progress += 1;
        Ok(())
    }
}

fn decoder_backlogged(source: &AppSrc, stats: &crate::stats::StreamStats) -> bool {
    let frames = source.current_level_buffers();
    frames >= max_backlog_frames(stats)
        || source.current_level_bytes() >= MAX_DECODE_BACKLOG_BYTES
        || (frames > 0
            && stats
                .oldest_queued_age()
                .is_some_and(|age| age > MAX_DECODE_BACKLOG_AGE))
}

fn decoder_needs_recovery(
    source: &AppSrc,
    stats: &crate::stats::StreamStats,
    stale_checkpoint: u64,
) -> bool {
    decoder_backlogged(source, stats)
        || stats
            .stale_frames
            .load(Ordering::Relaxed)
            .saturating_sub(stale_checkpoint)
            >= 3
}

async fn reset_decoder(source: &AppSrc, stats: Arc<crate::stats::StreamStats>) -> Result<()> {
    reset_decoder_with_fallback(source, stats, None).await
}

/// Milliseconds of video waiting for the decoder.
#[cfg(not(windows))]
fn queued_ms(source: &AppSrc) -> u32 {
    source
        .current_level_time()
        .map_or(0, |time| time.mseconds().min(u32::MAX as u64) as u32)
}

#[cfg(windows)]
fn queued_ms(source: &AppSrc) -> u32 {
    source.queued_time().as_millis().min(u32::MAX as u128) as u32
}

/// Queue one received access unit for decoding, identified by `key` (its
/// receive-ledger timestamp).
#[cfg(not(windows))]
fn push_frame(source: &AppSrc, bytes: bytes::Bytes, key: u64) -> Result<()> {
    let mut buffer = gst::Buffer::from_slice(bytes);
    stamp_video_buffer(buffer.get_mut().unwrap(), key);
    source.push_buffer(buffer)?;
    Ok(())
}

#[cfg(windows)]
fn push_frame(source: &AppSrc, bytes: bytes::Bytes, key: u64) -> Result<()> {
    source.push(bytes, key)
}

/// Drop everything queued or inside the decoder and start again at the next
/// keyframe, optionally with software decoding.
#[cfg(windows)]
async fn reset_decoder_with_fallback(
    source: &AppSrc,
    stats: Arc<crate::stats::StreamStats>,
    replacement: Option<&'static str>,
) -> Result<()> {
    let source = source.clone();
    // Waits for a frame being decoded; keep that off Tokio's I/O workers.
    tokio::task::spawn_blocking(move || source.reset(&stats, replacement)).await?
}

#[cfg(not(windows))]
async fn reset_decoder_with_fallback(
    source: &AppSrc,
    stats: Arc<crate::stats::StreamStats>,
    replacement: Option<&'static str>,
) -> Result<()> {
    let pipeline = source
        .parent()
        .context("decoder source has no pipeline")?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("decoder parent is not a pipeline"))?;
    // A state reset clears appsrc, parser, decoder surfaces and queued callbacks
    // together. Never leak/drop arbitrary dependent compressed frames in appsrc.
    // State changes may wait for a driver; keep them off Tokio's I/O workers.
    // Aborting an async receive task must not leave its blocking reset free to
    // resurrect the pipeline after the session owner has torn it down.
    struct PendingReset {
        pipeline: gst::Pipeline,
        active: Arc<Mutex<bool>>,
        complete: bool,
    }
    impl Drop for PendingReset {
        fn drop(&mut self) {
            if !self.complete {
                let mut active = self.active.lock().unwrap();
                *active = false;
                let _ = self.pipeline.set_state(gst::State::Null);
            }
        }
    }
    let mut guard = PendingReset {
        pipeline: pipeline.clone(),
        active: Arc::new(Mutex::new(true)),
        complete: false,
    };
    let active = guard.active.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let active = active.lock().unwrap();
        if !*active {
            return Ok(());
        }
        pipeline.set_state(gst::State::Ready)?;
        if let Some(state) = ffmpeg_media::state(&pipeline) {
            state.flush();
        }
        if let Some(replacement) = replacement {
            replace_decoder(&pipeline, replacement, stats.clone())?;
        }
        stats.reset_pending();
        pipeline.set_state(gst::State::Playing)?;
        Ok(())
    })
    .await??;
    guard.complete = true;
    Ok(())
}

async fn receive_video_inner(
    mut track: moq_net::track::Subscriber,
    source: AppSrc,
    dropped: Arc<AtomicU32>,
    stats: Arc<crate::stats::StreamStats>,
    keyframes: Option<tokio::sync::mpsc::Sender<crate::protocol::Event>>,
    meter: Option<Arc<Mutex<crate::congestion::DelayMeter>>>,
) -> Result<()> {
    // Lost decoder state otherwise waits for the host's next scheduled GOP.
    // The host rate-limits too; this only keeps the shared input queue clear.
    let mut last_keyframe_request: Option<Instant> = None;
    let mut request_keyframe = || {
        if let Some(events) = &keyframes
            && last_keyframe_request.is_none_or(|at| at.elapsed() >= Duration::from_millis(50))
        {
            last_keyframe_request = Some(Instant::now());
            let _ = events.try_send(crate::protocol::Event::RequestKeyframe { monitor: None });
        }
    };
    let mut current: Option<moq_net::group::Consumer> = None;
    let mut sequence = None;
    let mut stale_checkpoint = stats.stale_frames.load(Ordering::Relaxed);
    let mut error_checkpoint = stats.decode_errors.load(Ordering::Relaxed);
    let mut recoveries = RecoveryBudget::default();
    let mut decoder_started = None;
    // Use the backend itself, independent of the display label's codec,
    // bit depth, chroma and render node. Only replacement changes it.
    #[cfg(windows)]
    let mut decoder_name = source.decoder_backend();
    #[cfg(not(windows))]
    let mut decoder_name = source
        .parent()
        .and_then(|parent| parent.downcast::<gst::Pipeline>().ok())
        .and_then(|pipeline| ffmpeg_media::state(&pipeline))
        .map_or_else(
            || stats.decoder.lock().unwrap().clone(),
            |state| state.decoder_backend(),
        );
    let mut ready_checkpoint = stats.ready_frames.load(Ordering::Relaxed);
    let record_drop = |count: u32| {
        stats
            .skipped_groups
            .fetch_add(count as u64, Ordering::Relaxed);
        let _ = dropped.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
            Some(old.saturating_add(count))
        });
    };
    loop {
        match next_media_event(
            &mut track,
            &mut current,
            sequence,
            crate::protocol::MAX_FRAME,
        )
        .await?
        {
            MediaEvent::Group(next) => {
                if let Some(previous) = sequence {
                    record_drop(
                        next.sequence
                            .saturating_sub(previous)
                            .saturating_sub(1)
                            .min(u32::MAX as u64) as u32,
                    );
                }
                if let Some(old) = &mut current {
                    // A clean drained group may simply not have had its EOF
                    // branch polled yet. Count only genuinely unfinished GOPs.
                    if !matches!(old.finished().now_or_never(), Some(Ok(_))) {
                        record_drop(1);
                    }
                }
                sequence = Some(next.sequence);
                current = Some(next);
            }
            MediaEvent::Frame(frame) => match frame {
                Ok(Some((timestamp, arrived, bytes))) => {
                    // Hosts stamp frames once this client declares frame timing.
                    let (host_timing, bytes) = crate::protocol::FrameTiming::split(bytes);
                    if let Some(meter) = &meter {
                        meter.lock().unwrap().frame(
                            arrived,
                            Instant::now(),
                            timestamp.into(),
                            bytes.len(),
                        );
                    }
                    let ready = stats.ready_frames.load(Ordering::Relaxed);
                    if linux_software_fallback(&decoder_name).is_some()
                        && ready != ready_checkpoint
                        && !decoder_backlogged(&source, &stats)
                    {
                        // Startup may discard late frames, then catch up. Do not
                        // reset a now-healthy VA pipeline for those old samples.
                        stale_checkpoint = stats.stale_frames.load(Ordering::Relaxed);
                    }
                    ready_checkpoint = ready;
                    // VA allocation/driver startup can outlast a steady-state
                    // frame budget. Bound that allowance by time AND occupancy;
                    // repeated restarts must not prevent initialization forever.
                    let starting = va_starting(
                        &decoder_name,
                        *decoder_started.get_or_insert_with(Instant::now),
                        source.current_level_buffers(),
                        source.current_level_bytes(),
                    );
                    // A decode error leaves references inconsistent for the rest
                    // of this GOP, so it recovers even during startup grace.
                    let decode_failed =
                        stats.decode_errors.load(Ordering::Relaxed) != error_checkpoint;
                    if decode_failed
                        || (!starting && decoder_needs_recovery(&source, &stats, stale_checkpoint))
                    {
                        recoveries
                            .attempt(stats.ready_frames.load(Ordering::Relaxed), Instant::now())?;
                        let replacement = recoveries.replacement(&decoder_name, decode_failed);
                        tracing::warn!(
                            queued_bytes = source.current_level_bytes(),
                            queued_frames = source.current_level_buffers(),
                            queue_age_ms = stats.oldest_queued_age().map(|age| age.as_millis() as u64),
                            decoder = %stats.decoder.lock().unwrap(),
                            decode_failed,
                            "decoder failed or exceeded latency budget; resetting at next keyframe group"
                        );
                        // Abandon the complete remainder of this GOP, including
                        // this frame. next_media_event accepts only a newer group;
                        // the host starts every group with an independent keyframe.
                        current = None;
                        record_drop(1);
                        request_keyframe();
                        if let Some(replacement) = replacement {
                            tracing::warn!(
                                replacement,
                                "hardware decode repeatedly stalled; switching this session to software at the next keyframe"
                            );
                            reset_decoder_with_fallback(&source, stats.clone(), Some(replacement))
                                .await?;
                            decoder_name = replacement.into();
                            stats.software_fallback.store(true, Ordering::Relaxed);
                            recoveries = RecoveryBudget::default();
                        } else {
                            reset_decoder(&source, stats.clone()).await?;
                        }
                        stale_checkpoint = stats.stale_frames.load(Ordering::Relaxed);
                        error_checkpoint = stats.decode_errors.load(Ordering::Relaxed);
                        decoder_started = None;
                        continue;
                    }
                    let video_group = sequence.context("video frame arrived without a group")?;
                    let pts = stats.received_frame(
                        bytes.len(),
                        video_group,
                        crate::protocol::video_frame_age(timestamp),
                        host_timing,
                    );
                    push_frame(&source, bytes, pts)?;
                }
                Ok(None) => current = None,
                Err(error) => {
                    tracing::debug!(%error, "skipping incomplete video group");
                    record_drop(1);
                    request_keyframe();
                    current = None;
                }
            },
        }
    }
}

pub(crate) enum MediaEvent {
    Group(moq_net::group::Consumer),
    /// Send timestamp, arrival of the first byte, payload.
    Frame(Result<Option<(moq_net::Timestamp, Instant, bytes::Bytes)>>),
}

/// Preserve a partially-read frame when an older, reordered group arrives.
/// Only a genuinely newer group is allowed to cancel the in-flight payload.
pub(crate) async fn next_media_event(
    track: &mut moq_net::track::Subscriber,
    current: &mut Option<moq_net::group::Consumer>,
    sequence: Option<u64>,
    limit: usize,
) -> Result<MediaEvent> {
    let frame = async {
        match current {
            Some(group) => crate::protocol::read_timed_frame(group, limit).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(frame);
    loop {
        tokio::select! {
            biased;
            next = track.recv_group() => {
                let next = next?.context("media track closed")?;
                if sequence.is_none_or(|previous| next.sequence > previous) {
                    return Ok(MediaEvent::Group(next));
                }
            }
            frame = &mut frame => return Ok(MediaEvent::Frame(frame)),
        }
    }
}

/// Conservative AIMD policy; call at most once per second using interval deltas.
/// After five clean samples, recover on each clean report. The independent
/// network controller still bounds the encoder when the link is congested.
#[cfg(target_os = "linux")]
pub struct BitrateController {
    current: u32,
    ceiling: u32,
    clean_samples: u32,
}

#[cfg(target_os = "linux")]
impl BitrateController {
    pub fn new(ceiling: u32) -> Self {
        Self {
            current: ceiling,
            ceiling,
            clean_samples: 0,
        }
    }

    pub fn current(&self) -> u32 {
        self.current
    }

    pub fn observe(&mut self, queue_ms: u32, dropped_groups: u32) -> Option<u32> {
        let previous = self.current;
        if queue_ms > 80 || dropped_groups >= 2 {
            self.current = (self.current.saturating_mul(3) / 4).max(self.ceiling.min(500));
            self.clean_samples = 0;
        } else if queue_ms < 30 && dropped_groups == 0 {
            self.clean_samples = (self.clean_samples + 1).min(5);
            if self.clean_samples == 5 {
                self.current = self
                    .current
                    .saturating_add((self.ceiling / 20).max(100))
                    .min(self.ceiling);
            }
        } else {
            self.clean_samples = 0;
        }
        (previous != self.current).then_some(self.current)
    }
}

/// Delay-based rate control from the host's own QUIC statistics, sampled every
/// ~200 ms. A queue building at the bottleneck shows up as smoothed RTT rising
/// above its recent minimum long before frames are dropped, so this reacts in
/// a few hundred milliseconds instead of waiting for decoder backlog.
/// Random loss alone is not treated as congestion (QUIC retransmits it), only
/// heavy loss is. Combined with [`BitrateController`] by taking the minimum.
#[cfg(target_os = "linux")]
pub struct NetworkRateController {
    current: u32,
    ceiling: u32,
    /// Minimum RTT over the current and previous 10 s windows.
    min_rtt: [Option<Duration>; 2],
    window_start: Instant,
    clean_since: Instant,
    last_decrease: Option<Instant>,
    last_increase: Instant,
    packets: Option<(u64, u64)>,
}

#[cfg(target_os = "linux")]
impl NetworkRateController {
    const WINDOW: Duration = Duration::from_secs(10);

    pub fn new(ceiling: u32, now: Instant) -> Self {
        Self {
            current: ceiling,
            ceiling,
            min_rtt: [None, None],
            window_start: now,
            clean_since: now,
            last_decrease: None,
            last_increase: now,
            packets: None,
        }
    }

    pub fn current(&self) -> u32 {
        self.current
    }

    fn base_rtt(&self) -> Option<Duration> {
        self.min_rtt.iter().flatten().min().copied()
    }

    /// `sent`/`lost` are cumulative QUIC packet counters.
    pub fn observe(&mut self, now: Instant, rtt: Duration, sent: u64, lost: u64) -> Option<u32> {
        if now.duration_since(self.window_start) >= Self::WINDOW {
            self.min_rtt = [None, self.min_rtt[0]];
            self.window_start = now;
        }
        self.min_rtt[0] = Some(self.min_rtt[0].map_or(rtt, |min| min.min(rtt)));
        let base = self.base_rtt().unwrap_or(rtt);
        let (sent_delta, lost_delta) = self.packets.map_or((0, 0), |(s, l)| {
            (sent.saturating_sub(s), lost.saturating_sub(l))
        });
        self.packets = Some((sent, lost));
        let queueing = rtt.saturating_sub(base);
        // Random radio loss of a few percent is not congestion, and short
        // samples are noisy: only a fifth of packets lost counts as overload.
        let heavy_loss = sent_delta >= 50 && lost_delta * 5 > sent_delta;
        let overuse = queueing > Duration::from_millis(25).max(base / 2) || heavy_loss;
        let previous = self.current;
        if overuse {
            self.clean_since = now;
            // Let one decrease take effect (srtt lags by a few RTTs) before
            // cutting again, so a single queue does not collapse the rate.
            if self
                .last_decrease
                .is_none_or(|at| now.duration_since(at) >= Duration::from_millis(400))
            {
                self.current = (self.current.saturating_mul(3) / 4).max(self.ceiling.min(500));
                self.last_decrease = Some(now);
            }
        } else if now.duration_since(self.clean_since) >= Duration::from_secs(1)
            && now.duration_since(self.last_increase) >= Duration::from_secs(1)
        {
            // Multiplicative probing: about 5 s from half rate back to full.
            self.current = (self.current + self.current / 8 + 50).min(self.ceiling);
            self.last_increase = now;
        }
        (previous != self.current).then_some(self.current)
    }
}

/// Subscriber priorities for host→client tracks; higher preempts lower when
/// bandwidth is constrained. Input (client→host) uses 255. Control updates
/// (barriers, notices, pongs) are tiny; audio gaps are more noticeable than a
/// late video frame, which a newer frame supersedes anyway.
pub const UPDATES_PRIORITY: u8 = 200;
pub const AUDIO_PRIORITY: u8 = 150;
pub const VIDEO_PRIORITY: u8 = 0;

pub fn video_subscription() -> moq_net::track::Subscription {
    moq_net::track::Subscription::default()
        .with_latency_max(Duration::from_millis(100))
        .with_priority(VIDEO_PRIORITY)
}

pub fn audio_subscription() -> moq_net::track::Subscription {
    video_subscription().with_priority(AUDIO_PRIORITY)
}

/// `teleport doctor`: print the media checks.
#[cfg(windows)]
pub fn doctor() -> Result<()> {
    direct::doctor()
}

#[cfg(not(windows))]
pub fn doctor() -> Result<()> {
    let (report, missing) = doctor_report(true)?;
    for line in &report {
        println!("{line}");
    }
    require_plugins(&missing)
}

/// Host startup checks mandatory plugins. Its encoder selection probes the
/// requested codecs, so skip the full diagnostic matrix here.
#[cfg(target_os = "linux")]
pub fn check_host_media() -> Result<()> {
    let (report, missing) = doctor_report(false)?;
    for line in &report {
        tracing::debug!("doctor: {line}");
    }
    require_plugins(&missing)
}

#[cfg(not(windows))]
fn require_plugins(missing: &[&str]) -> Result<()> {
    ensure!(
        missing.is_empty(),
        "missing GStreamer plugins ({}); run inside nix develop",
        missing.join(", ")
    );
    Ok(())
}

/// The `teleport doctor` lines and the required GStreamer elements missing.
#[cfg(not(windows))]
fn doctor_report(probe_codecs: bool) -> Result<(Vec<String>, Vec<&'static str>)> {
    let direct = crate::ffmpeg::enabled()?;
    let mut report = vec![format!(
        "Video codec backend: {}",
        if direct {
            "direct FFmpeg"
        } else {
            "GStreamer (legacy)"
        }
    )];
    if direct && probe_codecs {
        ffmpeg_media::doctor_codecs(&mut report)?;
    }
    let mut missing = Vec::new();
    for name in [
        "queue",
        "capsfilter",
        "appsrc",
        "appsink",
        "h264parse",
        "avdec_h264",
        "videoconvert",
        "videoscale",
        "videoconvertscale",
    ] {
        if direct && matches!(name, "h264parse" | "avdec_h264") {
            continue;
        }
        required(&mut report, &mut missing, name);
    }
    #[cfg(target_os = "linux")]
    for name in [
        "pipewiresrc",
        "ximagesrc",
        "videotestsrc",
        "videorate",
        "x264enc",
    ] {
        if direct && name == "x264enc" {
            continue;
        }
        required(&mut report, &mut missing, name);
    }
    report.push(format!("GStreamer {}", gst::version_string()));
    for name in [
        "qsvh264enc",
        "qsvh265enc",
        "vah264enc",
        "nvh264enc",
        "h265parse",
        "x265enc",
        "vah265enc",
        "nvh265enc",
        "nvh264dec",
        "nvh265dec",
        "vah264dec",
        "vah265dec",
        "qsvh264dec",
        "qsvh265dec",
        "vtdec_hw",
        "avdec_h265",
        "opusenc",
        "opusdec",
        "pulsesrc",
        "autoaudiosink",
    ] {
        report.push(format!(
            "{name}: {} (optional)",
            if gst::ElementFactory::find(name).is_some() {
                "available"
            } else {
                "unavailable"
            }
        ));
    }
    Ok((report, missing))
}

#[cfg(not(windows))]
fn required(report: &mut Vec<String>, missing: &mut Vec<&'static str>, name: &'static str) {
    let found = gst::ElementFactory::find(name).is_some();
    report.push(format!("{name}: {}", if found { "ok" } else { "MISSING" }));
    if !found {
        missing.push(name);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    /// H7: a bitrate change the encoder cannot apply in place (x265; VA-API
    /// with TELEPORT_TEST_HARDWARE=1) must neither block the caller (the
    /// host's session task) nor stall frames. Prints the call time and the
    /// longest gap between encoded frames around the change.
    #[tokio::test]
    #[ignore = "requires GStreamer and FFmpeg encoders; prints timings"]
    async fn bitrate_reopen_keeps_frames_flowing() -> super::Result<()> {
        use super::*;
        gst::init()?;
        let mut cases = vec![(EncoderKind::Software, VideoCodec::H265)];
        if std::env::var_os("TELEPORT_TEST_HARDWARE").is_some() {
            cases.push((EncoderKind::Vaapi, VideoCodec::H264));
            cases.push((EncoderKind::Vaapi, VideoCodec::H265));
        }
        for (kind, codec) in cases {
            if !crate::ffmpeg::enabled()? {
                break;
            }
            let mut broadcast = moq_net::broadcast::Info::new().produce();
            let track = broadcast.create_track(codec.track(), None)?;
            let mut subscriber = track.subscribe(None);
            let pipeline = encoder(
                "videotestsrc is-live=true pattern=ball",
                (1280, 720),
                30,
                4000,
                track,
                kind,
                codec,
            )?;
            // Frame arrival times over 3 s; the change happens after 1 s.
            let arrivals = tokio::spawn(async move {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                let mut times = Vec::new();
                while let Ok(group) =
                    tokio::time::timeout_at(deadline, subscriber.recv_group()).await
                {
                    let mut group = group?.context("track closed")?;
                    while let Ok(frame) = tokio::time::timeout_at(
                        deadline,
                        crate::protocol::read_frame(&mut group, crate::protocol::MAX_FRAME),
                    )
                    .await
                    {
                        if frame?.is_none() {
                            break;
                        }
                        times.push(Instant::now());
                    }
                }
                anyhow::Ok(times)
            });
            tokio::time::sleep(Duration::from_secs(1)).await;
            let changed_at = Instant::now();
            pipeline.set_video_bitrate(2000)?;
            let call = changed_at.elapsed();
            let times = arrivals.await??;
            let longest = |after: bool| {
                times
                    .windows(2)
                    .filter(|pair| (pair[1] > changed_at) == after)
                    .map(|pair| pair[1] - pair[0])
                    .max()
                    .unwrap_or_default()
                    .as_secs_f64()
                    * 1000.0
            };
            println!(
                "REOPEN {kind:?} {codec:?}: set_video_bitrate {:.1} ms; longest frame gap {:.1} ms before, {:.1} ms after; {} frames",
                call.as_secs_f64() * 1000.0,
                longest(false),
                longest(true),
                times.len()
            );
            ensure!(pipeline.video_bitrate()? == 2000);
            ensure!(times.len() >= 20, "too few frames: {}", times.len());
            pipeline.error()?;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn auto_encoding_prefers_nvidia_before_intel_and_vaapi() {
        assert!(matches!(
            super::AUTO_ENCODERS,
            [
                super::EncoderKind::Nvidia,
                super::EncoderKind::Qsv,
                super::EncoderKind::Vaapi
            ]
        ));
    }

    #[test]
    fn nv12_output_opt_in_preserves_hdr_and_default_rgb_contracts() {
        let hdr = super::VideoFormat {
            codec: VideoCodec::H265,
            dynamic_range: DynamicRange::Hdr10,
            chroma444: false,
            ten_bit: false,
        };
        assert_eq!(
            decoder::output_fragment_for(hdr, true),
            decoder::output_fragment(hdr)
        );
        let sdr = VideoCodec::H264.into();
        assert!(decoder::output_fragment_for(sdr, false).contains("format=RGB"));
        if cfg!(target_os = "linux") {
            assert!(
                decoder::output_fragment_for(sdr, true).contains("format=NV12,colorimetry=bt709")
            );
        } else {
            assert_eq!(
                decoder::output_fragment_for(sdr, true),
                decoder::output_fragment(sdr)
            );
        }
    }

    #[test]
    fn nv12_planes_reject_invalid_layout_before_copying() {
        use super::Nv12Image;
        let y = vec![16; 32];
        let uv = vec![128; 16];
        let planes = Nv12Image::copy_planes(4, 4, &y, &uv, 8, 8).unwrap();
        assert_eq!(planes.y.len(), 28);
        assert_eq!(planes.uv.len(), 12);
        assert_eq!((planes.y_stride, planes.uv_stride), (8, 8));
        for (width, height, ys, uvs) in [
            (3, 4, 8, 8),
            (4, 3, 8, 8),
            (4, 4, -8, 8),
            (4, 4, 8, 0),
            (4, 4, 3, 8),
            (4, 4, 8, 3),
        ] {
            assert!(Nv12Image::copy_planes(width, height, &y, &uv, ys, uvs).is_err());
        }
        assert!(Nv12Image::copy_planes(4, 4, &y[..27], &uv, 8, 8).is_err());
        assert!(Nv12Image::copy_planes(4, 4, &y, &uv[..11], 8, 8).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires GStreamer software codecs"]
    fn nv12_sdr_roundtrip_preserves_planes_color_and_identity() -> Result<()> {
        gst::init()?;
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            let encoder = Pipeline(gst::parse::launch(&format!(
                "videotestsrc num-buffers=1 pattern=red ! video/x-raw,format=I420,colorimetry=bt709,width=320,height=180,framerate=30/1 ! {} ! {} ! {},stream-format=byte-stream,alignment=au ! appsink name=encoded sync=false",
                encoder_fragment(EncoderKind::Software, 30, 1000, codec), parser(codec), compressed_caps(codec)
            ))?.downcast::<gst::Pipeline>().unwrap());
            let sink = encoder
                .0
                .by_name("encoded")
                .unwrap()
                .downcast::<AppSink>()
                .unwrap();
            encoder.0.set_state(gst::State::Playing)?;
            let sample = sink
                .try_pull_sample(gst::ClockTime::from_seconds(3))
                .context("no red fixture")?;
            let bytes = sample.buffer().unwrap().map_readable()?;
            for prefer_nv12 in [false, true] {
                let stats = Arc::new(crate::stats::StreamStats::default());
                stats.decoder_recoveries.store(3, Ordering::Relaxed);
                let (pipeline, input, image) =
                    decoder_with_stats_output(true, stats.clone(), codec, prefer_nv12)?;
                let frame = present_keyframe(&stats, &input, &image, &pipeline, &bytes, 77)
                    .with_context(|| format!("no decoded red frame for {codec:?}"))?;
                assert_eq!(frame.video_group, Some(77));
                assert_eq!(frame.decoder_recovery, 3);
                assert_eq!((frame.width, frame.height), (320, 180));
                assert!(frame.hdr.is_none());
                if prefer_nv12 {
                    assert!(frame.data.is_empty());
                    let nv12 = frame.nv12.context("missing NV12 planes")?;
                    let close = |got: u8, reference: u8| {
                        assert!(got.abs_diff(reference) <= 8, "{got} != {reference}")
                    };
                    // Limited-range BT709 red, independent of row padding.
                    for row in 0..180 {
                        for col in 0..320 {
                            close(nv12.y[row * nv12.y_stride + col], 63);
                        }
                    }
                    for row in 0..90 {
                        for col in (0..320).step_by(2) {
                            close(nv12.uv[row * nv12.uv_stride + col], 102);
                            close(nv12.uv[row * nv12.uv_stride + col + 1], 240);
                        }
                    }
                } else {
                    assert!(frame.nv12.is_none());
                    assert!(frame.data[0] > 240 && frame.data[1] < 15 && frame.data[2] < 15);
                }
                assert!(stats.snapshot().decode_us > 0);
            }
        }
        Ok(())
    }

    use super::*;

    #[test]
    fn va_startup_grace_is_bounded_and_linux_only() {
        let now = Instant::now();
        for decoder in [
            "vah264dec",
            "vah265dec",
            "qsvh264dec",
            "qsvh265dec",
            "qsv",
            "vaapi",
            "vaapi@/dev/dri/renderD128",
        ] {
            assert_eq!(
                va_starting(decoder, now, 59, MAX_DECODE_BACKLOG_BYTES - 1),
                cfg!(target_os = "linux")
            );
            assert!(!va_starting(decoder, now - VA_STARTUP_GRACE, 0, 0));
            assert!(!va_starting(decoder, now, 60, 0));
            assert!(!va_starting(decoder, now, 0, MAX_DECODE_BACKLOG_BYTES));
        }
        for decoder in [
            "avdec_h264",
            "avdec_h265",
            "vtdec_hw",
            "nvh264dec",
            "nvh265dec",
            "unknown",
        ] {
            assert!(!va_starting(decoder, now, 0, 0));
            assert!(linux_software_fallback(decoder).is_none());
        }
        if cfg!(target_os = "linux") {
            assert_eq!(linux_software_fallback("vah264dec"), Some("avdec_h264"));
            assert_eq!(linux_software_fallback("vah265dec"), Some("avdec_h265"));
            assert_eq!(linux_software_fallback("qsvh264dec"), Some("avdec_h264"));
            assert_eq!(linux_software_fallback("qsvh265dec"), Some("avdec_h265"));
        }
    }

    #[test]
    fn hardware_fallback_uses_backend_and_fresh_progress() -> Result<()> {
        let mut budget = RecoveryBudget::default();
        let now = Instant::now();
        for _ in 0..2 {
            budget.attempt(0, now)?;
            assert!(budget.replacement("cuda", true).is_none());
        }
        budget.attempt(0, now)?;
        for backend in ["cuda", "videotoolbox", "d3d11va", "dxva2"] {
            assert_eq!(budget.replacement(backend, true), Some("software"));
            assert!(budget.replacement(backend, false).is_none());
        }
        if cfg!(target_os = "linux") {
            assert_eq!(
                budget.replacement("vaapi@/dev/dri/renderD129", false),
                Some("software")
            );
            assert_eq!(budget.replacement("qsv", true), Some("software"));
        }
        assert!(budget.replacement("software", true).is_none());
        budget.attempt(1, now)?;
        assert!(budget.replacement("cuda", true).is_none());
        Ok(())
    }

    async fn exercise_decoder_replacement(
        hardware: bool,
        encoder_kind: EncoderKind,
        prefer_nv12: bool,
    ) -> Result<()> {
        gst::init()?;
        for (codec, va, software) in [
            (VideoCodec::H264, "vah264dec", "avdec_h264"),
            (VideoCodec::H265, "vah265dec", "avdec_h265"),
        ] {
            if hardware && gst::ElementFactory::find(va).is_none() {
                eprintln!("skipping unavailable {va}");
                continue;
            }
            if !test_encoder_available(encoder_kind, codec) {
                eprintln!("skipping unavailable {encoder_kind:?} {codec:?}");
                continue;
            }
            let encoder = Pipeline(gst::parse::launch(&format!(
                "videotestsrc num-buffers=90 ! video/x-raw,format={},width=1280,height=720,framerate=60/1 ! {} ! {} config-interval=-1 ! {},stream-format=byte-stream,alignment=au ! appsink name=out sync=false",
                encoder_pixel_format(encoder_kind, codec), encoder_fragment(encoder_kind, 60, 4000, codec), parser(codec), compressed_caps(codec)
            ))?.downcast::<gst::Pipeline>().unwrap());
            let output = encoder
                .0
                .by_name("out")
                .unwrap()
                .downcast::<AppSink>()
                .unwrap();
            encoder.0.set_state(gst::State::Playing)?;
            let mut frames = Vec::new();
            for _ in 0..90 {
                let sample = output
                    .try_pull_sample(gst::ClockTime::from_seconds(3))
                    .context("replacement fixture encoder stalled")?;
                frames.push(bytes::Bytes::copy_from_slice(
                    sample.buffer().unwrap().map_readable()?.as_slice(),
                ));
            }
            let stats = Arc::new(crate::stats::StreamStats::default());
            let (pipeline, input, image) =
                decoder_with_stats_output(true, stats.clone(), codec, prefer_nv12)?;
            if hardware {
                // Explicitly select VA even on systems whose default candidate
                // is NVDEC. Production replacement only targets software.
                pipeline.0.set_state(gst::State::Ready)?;
                let old = pipeline.0.by_name("video_decoder").unwrap();
                let sink = old.static_pad("sink").unwrap();
                let src = old.static_pad("src").unwrap();
                let upstream = sink.peer().unwrap();
                let downstream = src.peer().unwrap();
                let next = gst::ElementFactory::make(va)
                    .name("video_decoder")
                    .build()?;
                old.set_state(gst::State::Null)?;
                upstream.unlink(&sink)?;
                src.unlink(&downstream)?;
                pipeline.0.remove(&old)?;
                pipeline.0.add(&next)?;
                upstream.link(&next.static_pad("sink").unwrap())?;
                next.static_pad("src").unwrap().link(&downstream)?;
                instrument_decoder_output(&pipeline.0, stats.clone())?;
                *stats.decoder.lock().unwrap() = va.to_owned();
                pipeline.0.set_state(gst::State::Playing)?;
            }
            let original = pipeline.0.by_name("video_decoder").unwrap();
            for group in [70, 71] {
                let before = stats.ready_frames.load(Ordering::Relaxed);
                for bytes in &frames {
                    let key = stats.received(bytes.len(), group);
                    let mut buffer = gst::Buffer::from_slice(bytes.clone());
                    stamp_video_buffer(buffer.get_mut().unwrap(), key);
                    input.push_buffer(buffer)?;
                    tokio::time::sleep(Duration::from_micros(16_667)).await;
                }
                // No EOS: the replacement must publish useful live output,
                // rather than only drain successfully when the stream ends.
                let deadline = Instant::now() + Duration::from_secs(3);
                while stats.ready_frames.load(Ordering::Relaxed) < before + 85 {
                    ensure!(
                        Instant::now() < deadline,
                        "{codec:?} hardware={hardware} group={group}: insufficient sustained fresh output"
                    );
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let frame = image
                    .lock()
                    .unwrap()
                    .take()
                    .context("missing live replacement image")?;
                assert_eq!(frame.video_group, Some(group));
                assert_eq!((frame.width, frame.height), (1280, 720));
                assert_eq!(frame.decoder_recovery, group - 70);
                assert_eq!(frame.nv12.is_some(), prefer_nv12);
                assert_eq!(stats.unmatched_frames.load(Ordering::Relaxed), 0);
                let snapshot = stats.snapshot();
                assert!(snapshot.decoder_us > 0);
                assert!(snapshot.conversion_us > 0);
                if group == 70 {
                    reset_decoder_with_fallback(&input, stats.clone(), Some(software)).await?;
                    assert_ne!(pipeline.0.by_name("video_decoder").unwrap(), original);
                    assert_eq!(original.current_state(), gst::State::Null);
                    assert_eq!(&*stats.decoder.lock().unwrap(), software);
                    assert_eq!(stats.decoder_recoveries.load(Ordering::Relaxed), 1);
                    assert_eq!(
                        pipeline.0.by_name("in").unwrap(),
                        input.clone().upcast::<gst::Element>()
                    );
                }
            }
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires GStreamer software codecs; checks live replacement without EOS"]
    async fn software_decoder_replacement_preserves_live_frames() -> Result<()> {
        exercise_decoder_replacement(false, EncoderKind::Software, false).await
    }

    #[tokio::test]
    #[ignore = "requires available VA decoders; exercises sustained 720p60 fallback"]
    async fn va_decoder_fallback_preserves_live_frames() -> Result<()> {
        exercise_decoder_replacement(true, EncoderKind::Software, false).await
    }

    #[tokio::test]
    #[ignore = "requires NVIDIA encoder and VA decoder hardware"]
    async fn nvidia_to_va_decoder_fallback_preserves_live_frames() -> Result<()> {
        exercise_decoder_replacement(true, EncoderKind::Nvidia, false).await
    }

    #[tokio::test]
    #[ignore = "requires available VA decoders; sustained NV12 720p60 and live fallback"]
    async fn nv12_va_decoder_fallback_preserves_live_frames() -> Result<()> {
        exercise_decoder_replacement(true, EncoderKind::Software, true).await
    }

    #[tokio::test]
    #[ignore = "requires GStreamer software codecs; sustained NV12 720p60 live replacement"]
    async fn nv12_software_decoder_replacement_preserves_live_frames() -> Result<()> {
        exercise_decoder_replacement(false, EncoderKind::Software, true).await
    }

    #[test]
    #[ignore = "requires GStreamer software codecs; injects a slow raw-frame consumer"]
    fn nv12_raw_queue_bounds_slow_conversion_without_dropping_compressed_frames() -> Result<()> {
        gst::init()?;
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            let encoder = Pipeline(gst::parse::launch(&format!(
                "videotestsrc num-buffers=1 ! video/x-raw,format=I420,colorimetry=bt709,width=320,height=180,framerate=60/1 ! {} ! {} ! {},stream-format=byte-stream,alignment=au ! appsink name=out sync=false",
                encoder_fragment(EncoderKind::Software, 60, 1000, codec), parser(codec), compressed_caps(codec)
            ))?.downcast::<gst::Pipeline>().unwrap());
            let output = encoder
                .0
                .by_name("out")
                .unwrap()
                .downcast::<AppSink>()
                .unwrap();
            encoder.0.set_state(gst::State::Playing)?;
            let sample = output
                .try_pull_sample(gst::ClockTime::from_seconds(3))
                .context("no queue fixture")?;
            let bytes = sample.buffer().unwrap().map_readable()?;
            let stats = Arc::new(crate::stats::StreamStats::default());
            let (pipeline, input, image) =
                decoder_with_stats_output(true, stats.clone(), codec, true)?;
            let queue = pipeline
                .0
                .by_name("decoded_queue")
                .context("missing bounded raw queue")?;
            let stalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let first = stalled.clone();
            queue
                .static_pad("src")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    if !first.swap(true, Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(150));
                    }
                    gst::PadProbeReturn::Ok
                });
            let decoded = Arc::new(AtomicU32::new(0));
            let seen = decoded.clone();
            pipeline
                .0
                .by_name("video_decoder")
                .unwrap()
                .static_pad("src")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    seen.fetch_add(1, Ordering::Relaxed);
                    gst::PadProbeReturn::Ok
                });
            for group in 1..=30 {
                let key = stats.received(bytes.len(), group);
                let mut buffer = gst::Buffer::from_mut_slice(bytes.to_vec());
                stamp_video_buffer(buffer.get_mut().unwrap(), key);
                input.push_buffer(buffer)?;
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while decoded.load(Ordering::Relaxed) < 30 {
                pipeline.error()?;
                assert!(queue.property::<u32>("current-level-buffers") <= 1);
                ensure!(
                    Instant::now() < deadline,
                    "compressed input stopped draining"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(stalled.load(Ordering::Relaxed));
            assert_eq!(input.current_level_buffers(), 0);
            let frame = loop {
                if let Some(frame) = image.lock().unwrap().take()
                    && frame.video_group == Some(30)
                {
                    break frame;
                }
                pipeline.error()?;
                ensure!(
                    Instant::now() < deadline,
                    "latest raw-frame identity did not progress"
                );
                std::thread::sleep(Duration::from_millis(1));
            };
            assert!(frame.nv12.is_some());
            assert_eq!(frame.decoder_recovery, 0);
            assert!(
                stats.snapshot().decoded_frames < 30,
                "slow consumer should drop raw frames"
            );
            assert_eq!(stats.unmatched_frames.load(Ordering::Relaxed), 0);
        }
        Ok(())
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    #[ignore = "requires GStreamer software codecs; injects persistent VA-like stalls"]
    async fn repeated_linux_decoder_stalls_automatically_fall_back() -> Result<()> {
        gst::init()?;
        let encoder = Pipeline(gst::parse::launch(
            "videotestsrc num-buffers=1 ! video/x-raw,format=I420,width=320,height=180,framerate=60/1 ! x264enc tune=zerolatency speed-preset=ultrafast bframes=0 threads=2 ! h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=out sync=false"
        )?.downcast::<gst::Pipeline>().unwrap());
        let output = encoder
            .0
            .by_name("out")
            .unwrap()
            .downcast::<AppSink>()
            .unwrap();
        encoder.0.set_state(gst::State::Playing)?;
        let sample = output
            .try_pull_sample(gst::ClockTime::from_seconds(3))
            .context("missing fixture keyframe")?;
        let keyframe =
            bytes::Bytes::copy_from_slice(sample.buffer().unwrap().map_readable()?.as_slice());
        let stats = Arc::new(crate::stats::StreamStats::default());
        let (pipeline, input, image) = decoder_with_stats(true, stats.clone(), VideoCodec::H264)?;
        // Emulate an overloaded VA driver without requiring GPU hardware. The
        // old element's blocking probe disappears when replacement succeeds.
        *stats.decoder.lock().unwrap() = "vah264dec".to_owned();
        pipeline
            .0
            .by_name("video_decoder")
            .unwrap()
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, |_, _| {
                std::thread::sleep(Duration::from_millis(250));
                gst::PadProbeReturn::Ok
            });
        let origin = moq_net::Origin::random().produce();
        let mut broadcast =
            origin.create_broadcast("fallback", moq_net::broadcast::Route::new())?;
        let mut track = broadcast.create_track("video", moq_net::track::Info::default())?;
        let subscriber = track.subscribe(None);
        let reader_stats = stats.clone();
        let task = tokio::spawn(async move {
            receive_video_inner(
                subscriber,
                input,
                Arc::new(AtomicU32::new(0)),
                reader_stats,
                None,
                None,
            )
            .await
        });
        let result = async {
            let deadline = Instant::now() + Duration::from_secs(12);
            let mut sequence = 0;
            let mut switched_at = None;
            loop {
                ensure!(
                    !task.is_finished(),
                    "receive loop disconnected instead of falling back"
                );
                ensure!(
                    Instant::now() < deadline,
                    "automatic fallback did not publish a fresh frame"
                );
                sequence += 1;
                let mut group = track.create_group(moq_net::group::Info { sequence })?;
                group.write_frame(moq_net::Timestamp::now(), keyframe.clone())?;
                group.finish()?;
                tokio::time::sleep(Duration::from_millis(20)).await;
                if *stats.decoder.lock().unwrap() == "avdec_h264" {
                    let switched = *switched_at.get_or_insert(sequence);
                    if let Some(frame) = image.lock().unwrap().take()
                        && frame.video_group.is_some_and(|group| group > switched)
                    {
                        assert!(frame.decoder_recovery >= 3);
                        assert!(stats.ready_frames.load(Ordering::Relaxed) > 0);
                        break;
                    }
                }
            }
            Ok(())
        }
        .await;
        task.abort();
        let _ = task.await;
        result
    }

    #[test]
    fn recovery_requires_fresh_progress_even_when_failures_are_slow() {
        let now = Instant::now();
        let mut budget = RecoveryBudget::default();
        for index in 0..5 {
            budget
                .attempt(1, now + Duration::from_secs(index * 4))
                .unwrap();
        }
        assert!(budget.attempt(1, now + Duration::from_secs(20)).is_err());
        // Stale outputs do not count as fresh progress; a real ready frame does.
        assert!(budget.attempt(2, now + Duration::from_secs(24)).is_ok());
        // A burst after a network stall: rapid, but each recovery made progress.
        let mut rapid = RecoveryBudget::default();
        for index in 0..20 {
            rapid.attempt(index, now).unwrap();
        }
        // Rapid recoveries without progress remain fatal.
        let mut stuck = RecoveryBudget::default();
        for _ in 0..5 {
            stuck.attempt(1, now).unwrap();
        }
        assert!(stuck.attempt(1, now).is_err());
    }

    const TEST_ENCODERS: [EncoderKind; 4] = [
        EncoderKind::Software,
        EncoderKind::Qsv,
        EncoderKind::Vaapi,
        EncoderKind::Nvidia,
    ];

    #[test]
    fn qsv_cli_and_low_latency_fragments_preserve_codec_precision() {
        use clap::ValueEnum;
        for value in ["qsv", "quick-sync"] {
            assert!(matches!(
                EncoderKind::from_str(value, false).unwrap(),
                EncoderKind::Qsv
            ));
        }
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            let fragment = encoder_fragment(EncoderKind::Qsv, 60, 8000, codec);
            assert!(fragment.starts_with(match codec {
                VideoCodec::H264 => "qsvh264enc ",
                _ => "qsvh265enc ",
            }));
            for property in [
                "bitrate=8000",
                "gop-size=15",
                "b-frames=0",
                "low-latency=true",
                "target-usage=7",
                "rate-control=cbr",
            ] {
                assert!(
                    fragment.contains(property),
                    "missing {property}: {fragment}"
                );
            }
            assert!(fragment.contains(match codec {
                VideoCodec::H264 => "idr-interval=0",
                _ => "idr-interval=1",
            }));
            assert_eq!(encoder_pixel_format(EncoderKind::Qsv, codec), "NV12");
        }
        let hdr = VideoFormat {
            codec: VideoCodec::H265,
            dynamic_range: DynamicRange::Hdr10,
            chroma444: false,
            ten_bit: false,
        };
        assert_eq!(encoder_pixel_format(EncoderKind::Qsv, hdr), "P010_10LE");
        assert!(encoder_fragment(EncoderKind::Qsv, 60, 8000, hdr).ends_with("profile=main-10"));
        assert!(
            encoder_fragment(EncoderKind::Qsv, 60, 8000, VideoCodec::H265)
                .ends_with("profile=main")
        );
        assert!(
            encoder_fragment(EncoderKind::Qsv, 1, 8000, VideoCodec::H264).contains("gop-size=1")
        );
        assert!(
            VideoFormat {
                codec: VideoCodec::H264,
                dynamic_range: DynamicRange::Hdr10,
                chroma444: false,
                ten_bit: false,
            }
            .validate()
            .is_err()
        );
    }

    fn test_encoder_available(kind: EncoderKind, format: impl Into<VideoFormat>) -> bool {
        if matches!(kind, EncoderKind::Software) {
            return true;
        }
        match select_encoder(kind, 640, 360, 60, 2000, format) {
            Ok(_) => true,
            Err(error) => {
                eprintln!("SKIP {kind:?}: hardware output unavailable: {error:#}");
                false
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires software/hardware HEVC Main 10 and media plugins"]
    async fn hdr_main10_stream_preserves_p010_levels_and_generation() -> Result<()> {
        gst::init()?;
        let format = VideoFormat {
            codec: VideoCodec::H265,
            dynamic_range: DynamicRange::Hdr10,
            chroma444: false,
            ten_bit: false,
        };
        for kind in TEST_ENCODERS {
            if !test_encoder_available(kind, format) {
                continue;
            }
            for (pattern, expected) in [("black", 64_i32), ("white", 940), ("gradient", -1)] {
                let mut broadcast = moq_net::broadcast::Info::new().produce();
                let video = broadcast.create_track("h265", None)?;
                let mut consumer = video
                    .clone()
                    .subscribe(moq_net::track::Subscription::default().with_group_start(0));
                let _encoder = encoder(
                    &format!(
                        "videotestsrc is-live=true pattern={pattern} ! capsfilter name=hdr_source caps=video/x-raw,format=RGB10A2_LE,colorimetry=1:1:14:7,width=320,height=512,framerate=30/1"
                    ),
                    (320, 512),
                    30,
                    8000,
                    video,
                    kind,
                    format,
                )?;
                let stats = Arc::new(crate::stats::StreamStats::default());
                prepare_decoder(false, format)?;
                let (_decoder, source, image) = decoder_with_stats(false, stats.clone(), format)?;
                let mut group = tokio::time::timeout(Duration::from_secs(3), consumer.recv_group())
                    .await??
                    .context("missing HDR group")?;
                let sequence = group.sequence;
                let bytes = crate::protocol::read_frame(&mut group, crate::protocol::MAX_FRAME)
                    .await?
                    .context("missing HDR frame")?;
                let pts = stats.received(bytes.len(), sequence);
                let mut buffer = gst::Buffer::from_slice(bytes);
                stamp_video_buffer(buffer.get_mut().unwrap(), pts);
                source.push_buffer(buffer)?;
                source.end_of_stream()?;
                let deadline = Instant::now() + Duration::from_secs(3);
                let frame = loop {
                    if let Some(frame) = image.lock().unwrap().take() {
                        break frame;
                    }
                    ensure!(Instant::now() < deadline, "no decoded HDR frame");
                    tokio::time::sleep(Duration::from_millis(2)).await;
                };
                assert_eq!(frame.video_group, Some(sequence));
                assert!(frame.data.is_empty());
                let hdr = frame.hdr.context("missing HDR planes")?;
                assert!(hdr.y_stride >= 640 && hdr.uv_stride >= 640);
                let luma = u16::from_le_bytes([hdr.y[0], hdr.y[1]]) >> 6;
                let chroma = u16::from_le_bytes([hdr.uv[0], hdr.uv[1]]) >> 6;
                if expected >= 0 {
                    ensure!(
                        (i32::from(luma) - expected).abs() <= 12,
                        "{kind:?} {pattern}: expected Y {expected}, got {luma}"
                    );
                } else {
                    let levels: std::collections::BTreeSet<_> = hdr
                        .y
                        .chunks_exact(2)
                        .map(|v| u16::from_le_bytes([v[0], v[1]]) >> 6)
                        .collect();
                    ensure!(
                        levels.len() > 256,
                        "{kind:?} gradient retained only {} distinct luma levels",
                        levels.len()
                    );
                    eprintln!(
                        "{kind:?} HDR gradient: {} distinct decoded luma levels",
                        levels.len()
                    );
                }
                ensure!(
                    (i32::from(chroma) - 512).abs() <= 12,
                    "wrong neutral chroma {chroma}"
                );
                eprintln!("{kind:?} HDR {pattern}: P010 Y={luma}, UV={chroma}, group={sequence}");
            }
        }
        Ok(())
    }

    #[test]
    fn hdr_contract_rejects_sdr_or_wrong_range() {
        gst::init().unwrap();
        assert!(
            VideoFormat {
                codec: VideoCodec::H264,
                dynamic_range: DynamicRange::Hdr10,
                chroma444: false,
                ten_bit: false,
            }
            .validate()
            .is_err()
        );
        let caps: gst::Caps =
            "video/x-raw,format=RGB10A2_LE,width=320,height=180,colorimetry=1:1:14:7"
                .parse()
                .unwrap();
        assert!(
            validate_hdr_raw(&gstreamer_video::VideoInfo::from_caps(&caps).unwrap(), true).is_ok()
        );
        let caps: gst::Caps = "video/x-raw,format=RGB10A2_LE,width=320,height=180,colorimetry=sRGB"
            .parse()
            .unwrap();
        assert!(
            validate_hdr_raw(&gstreamer_video::VideoInfo::from_caps(&caps).unwrap(), true).is_err()
        );
        assert!(validate_hdr_color(&"bt2100-pq".parse().unwrap(), true).is_err());
    }

    #[test]
    #[ignore = "requires x265 encoder plugins"]
    fn hdr_encoder_rejects_sdr_capture_without_publishing_frames() -> Result<()> {
        gst::init()?;
        let mut broadcast = moq_net::broadcast::Info::new().produce();
        let video = broadcast.create_track("h265", None)?;
        let format = VideoFormat {
            codec: VideoCodec::H265,
            dynamic_range: DynamicRange::Hdr10,
            chroma444: false,
            ten_bit: false,
        };
        let result = encoder(
            "videotestsrc is-live=true ! capsfilter name=hdr_source caps=video/x-raw,format=RGB,width=320,height=180,framerate=30/1,colorimetry=sRGB",
            (320, 180),
            30,
            2000,
            video,
            EncoderKind::Software,
            format,
        );
        ensure!(result.is_err(), "SDR source was accepted as HDR");
        Ok(())
    }

    #[test]
    #[ignore = "requires software/hardware video encoders"]
    fn encoder_timings_use_segment_running_time() -> Result<()> {
        gst::init()?;
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            for kind in TEST_ENCODERS {
                if !test_encoder_available(kind, codec) {
                    continue;
                }
                let pipeline = Pipeline(gst::parse::launch(&format!(
                    "videotestsrc num-buffers=6 ! video/x-raw,format={},width=640,height=360,framerate=60/1 ! {} ! appsink name=out sync=false",
                    encoder_pixel_format(kind, codec), encoder_fragment(kind, 60, 2000, codec)
                ))?.downcast::<gst::Pipeline>().unwrap());
                let metrics = pipeline.encoder_metrics()?;
                let sink = pipeline
                    .0
                    .by_name("out")
                    .unwrap()
                    .downcast::<AppSink>()
                    .unwrap();
                pipeline.0.set_state(gst::State::Playing)?;
                for _ in 0..6 {
                    ensure!(
                        sink.try_pull_sample(gst::ClockTime::from_seconds(3))
                            .is_some(),
                        "missing encoded frame"
                    );
                }
                ensure!(
                    metrics.encode_us.load(Ordering::Relaxed) > 0,
                    "missing encoder timing for {kind:?} {codec:?}"
                );
                eprintln!("encoder timing matched {kind:?} {codec:?}");
            }
        }
        Ok(())
    }

    /// Push one keyframe (`bytes`, video group `group`), end the stream and
    /// return the frame the decoder presents for it.
    ///
    /// The decoder presents nothing older than 250 ms, and its start-up on a
    /// slow machine can take that long by itself, so a keyframe sent to a cold
    /// decoder may be dropped as stale (production recovers by asking for a
    /// fresh keyframe; CI's ubuntu runner hit "capture/decoder reached end of
    /// stream" this way). So warm the decoder with one copy first, wait until
    /// it has taken that in, and only then send the copy that must be
    /// presented. Either copy may be the one shown: both carry `group`.
    fn present_keyframe(
        stats: &crate::stats::StreamStats,
        input: &AppSrc,
        image: &LatestImage,
        pipeline: &Pipeline,
        bytes: &[u8],
        group: u64,
    ) -> Result<Image> {
        let push = || -> Result<()> {
            let key = stats.received(bytes.len(), group);
            let mut buffer = gst::Buffer::from_mut_slice(bytes.to_vec());
            stamp_video_buffer(buffer.get_mut().unwrap(), key);
            input.push_buffer(buffer)?;
            Ok(())
        };
        push()?;
        // Decoders that hold a frame until the next one show nothing here;
        // the second copy (or the end of stream) releases it.
        let warm = Instant::now() + Duration::from_secs(2);
        while image.lock().unwrap().is_none()
            && stats.decoded_frames.load(Ordering::Relaxed) == 0
            && stats.stale_frames.load(Ordering::Relaxed) == 0
            && Instant::now() < warm
        {
            pipeline.error()?;
            std::thread::sleep(Duration::from_millis(5));
        }
        push()?;
        input.end_of_stream()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(frame) = image.lock().unwrap().take() {
                return Ok(frame);
            }
            pipeline.error().with_context(|| {
                format!(
                    "no decoded frame ({} stale)",
                    stats.stale_frames.load(Ordering::Relaxed)
                )
            })?;
            ensure!(Instant::now() < deadline, "no decoded frame in time");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    #[ignore = "requires GStreamer software encoders and available video decoders"]
    fn decoded_frames_preserve_generation_for_both_codecs() -> Result<()> {
        gst::init()?;
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            for force_software in [true, false] {
                let stats = Arc::new(crate::stats::StreamStats::default());
                prepare_decoder(force_software, codec)?;
                let (decoded, input, image) =
                    decoder_with_stats(force_software, stats.clone(), codec)?;
                let encoder = Pipeline(gst::parse::launch(&format!(
                    "videotestsrc num-buffers=1 ! video/x-raw,format=I420,width=320,height=180,framerate=30/1 \
                     ! {} ! {} ! {},stream-format=byte-stream,alignment=au \
                     ! appsink name=encoded sync=false",
                    encoder_fragment(EncoderKind::Software, 30, 1000, codec), parser(codec), compressed_caps(codec)
                ))?.downcast::<gst::Pipeline>().unwrap());
                let sink = encoder
                    .0
                    .by_name("encoded")
                    .unwrap()
                    .downcast::<AppSink>()
                    .unwrap();
                encoder.0.set_state(gst::State::Playing)?;
                let sample = sink
                    .try_pull_sample(gst::ClockTime::from_seconds(3))
                    .context("no encoded fixture")?;
                let bytes = sample
                    .buffer()
                    .context("missing fixture buffer")?
                    .map_readable()?;
                let frame = present_keyframe(&stats, &input, &image, &decoded, &bytes, 77)
                    .with_context(|| format!("no decoded generation frame for {codec:?}"))?;
                eprintln!(
                    "generation preserved: {codec:?} {}",
                    stats.decoder.lock().unwrap()
                );
                assert_eq!(frame.video_group, Some(77));
                assert_eq!((frame.width, frame.height), (320, 180));
                assert!(stats.snapshot().decode_us > 0);
                drop(decoded);
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires software encoders and native hardware decoder plugins"]
    fn sustained_decodes_preserve_every_generation() -> Result<()> {
        gst::init()?;
        let _ = tracing_subscriber::fmt()
            .with_env_filter("teleport=debug")
            .try_init();
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            for kind in TEST_ENCODERS {
                if !test_encoder_available(kind, codec) {
                    continue;
                }
                let stats = Arc::new(crate::stats::StreamStats::default());
                prepare_decoder(false, codec)?;
                let (decoded, input, _image) = decoder_with_stats(false, stats.clone(), codec)?;
                // Deliberately destroy presentation PTS on every decoded frame:
                // generation and receive timing must use reference metadata.
                decoded
                    .0
                    .by_name("frames")
                    .unwrap()
                    .static_pad("sink")
                    .unwrap()
                    .add_probe(gst::PadProbeType::BUFFER, |_, info| {
                        if let Some(buffer) = info.buffer_mut() {
                            buffer.make_mut().set_pts(gst::ClockTime::ZERO);
                        }
                        gst::PadProbeReturn::Ok
                    });
                let encoder = Pipeline(gst::parse::launch(&format!(
                "videotestsrc num-buffers=60 ! video/x-raw,format={},width=1920,height=1080,framerate=60/1 \
                ! {} ! {} ! {},stream-format=byte-stream,alignment=au ! appsink name=encoded sync=false",
                encoder_pixel_format(kind, codec), encoder_fragment(kind, 60, 8000, codec), parser(codec), compressed_caps(codec)
            ))?.downcast::<gst::Pipeline>().unwrap());
                let sink = encoder
                    .0
                    .by_name("encoded")
                    .unwrap()
                    .downcast::<AppSink>()
                    .unwrap();
                encoder.0.set_state(gst::State::Playing)?;
                for index in 0..60 {
                    let sample = sink
                        .try_pull_sample(gst::ClockTime::from_seconds(3))
                        .context("missing encoded frame")?;
                    let bytes = sample.buffer().unwrap().map_readable()?;
                    let group = 10 + index / 15;
                    let pts = stats.received(bytes.len(), group);
                    let mut buffer = gst::Buffer::from_mut_slice(bytes.to_vec());
                    stamp_video_buffer(buffer.get_mut().unwrap(), pts);
                    input.push_buffer(buffer)?;
                    // Model bursty QUIC delivery rather than perfect frame pacing.
                    std::thread::sleep(Duration::from_millis(
                        [0, 0, 50, 0, 10, 40][index as usize % 6],
                    ));
                }
                input.end_of_stream()?;
                let deadline = Instant::now() + Duration::from_secs(3);
                while stats.decoded_frames.load(Ordering::Relaxed) < 60 {
                    ensure!(
                        Instant::now() < deadline,
                        "only {} decoded frames for {codec:?}",
                        stats.decoded_frames.load(Ordering::Relaxed)
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                ensure!(
                    stats.unmatched_frames.load(Ordering::Relaxed) == 0,
                    "{codec:?}: {} unmatched decoded PTS",
                    stats.unmatched_frames.load(Ordering::Relaxed)
                );
                eprintln!("60/60 generation timestamps matched for {codec:?} {kind:?}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires GStreamer appsrc; checks delayed internal-output pressure"]
    async fn stale_internal_output_recovers_even_with_empty_input_queue() -> Result<()> {
        gst::init()?;
        let pipeline = Pipeline(
            gst::parse::launch("appsrc name=in is-live=true ! fakesink sync=false")?
                .downcast::<gst::Pipeline>()
                .unwrap(),
        );
        let input = pipeline
            .0
            .by_name("in")
            .unwrap()
            .downcast::<AppSrc>()
            .unwrap();
        pipeline.0.set_state(gst::State::Playing)?;
        let stats = Arc::new(crate::stats::StreamStats::default());
        assert_eq!(input.current_level_buffers(), 0);
        assert!(!decoder_needs_recovery(&input, &stats, 0));
        // Model a driver accepting input promptly but delivering late output.
        stats.stale_frames.store(3, Ordering::Relaxed);
        assert!(decoder_needs_recovery(&input, &stats, 0));
        reset_decoder(&input, stats.clone()).await?;
        assert_eq!(stats.snapshot().decoder_recoveries, 1);
        assert!(!decoder_needs_recovery(&input, &stats, 3));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires GStreamer; exercises cancellation of a blocked state reset"]
    async fn cancelled_decoder_reset_finishes_in_null_state() -> Result<()> {
        gst::init()?;
        let pipeline = Pipeline(gst::parse::launch(
            "appsrc name=in is-live=true format=time ! identity name=slow ! fakesink sync=false"
        )?.downcast::<gst::Pipeline>().unwrap());
        let input = pipeline
            .0
            .by_name("in")
            .unwrap()
            .downcast::<AppSrc>()
            .unwrap();
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let signal = entered.clone();
        pipeline
            .0
            .by_name("slow")
            .unwrap()
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                signal.store(true, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(250));
                gst::PadProbeReturn::Ok
            });
        pipeline.0.set_state(gst::State::Playing)?;
        input.push_buffer(gst::Buffer::from_slice(vec![0u8; 16]))?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while !entered.load(Ordering::Relaxed) {
            ensure!(Instant::now() < deadline, "probe never blocked");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let reset = tokio::spawn(async move {
            reset_decoder(&input, Arc::new(crate::stats::StreamStats::default())).await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        reset.abort();
        let _ = reset.await;
        // Any detached worker has completed or observed cancellation before this
        // assertion. It cannot set Playing after cleanup.
        assert_eq!(pipeline.0.current_state(), gst::State::Null);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires GStreamer software codecs; injects a decoder stall"]
    async fn decoder_backlog_discards_gop_and_recovers_at_fresh_keyframe() -> Result<()> {
        gst::init()?;
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            let encoder = Pipeline(gst::parse::launch(&format!(
                "videotestsrc num-buffers=20 ! video/x-raw,format=I420,width=320,height=180,framerate=30/1 ! {} ! {} config-interval=-1 ! {},stream-format=byte-stream,alignment=au ! appsink name=out sync=false",
                encoder_fragment(EncoderKind::Software, 30, 1000, codec), parser(codec), compressed_caps(codec)
            ))?.downcast::<gst::Pipeline>().unwrap());
            let output = encoder
                .0
                .by_name("out")
                .unwrap()
                .downcast::<AppSink>()
                .unwrap();
            encoder.0.set_state(gst::State::Playing)?;
            let mut frames = Vec::new();
            for _ in 0..20 {
                let sample = output
                    .try_pull_sample(gst::ClockTime::from_seconds(3))
                    .context("encoder stalled")?;
                frames.push(bytes::Bytes::copy_from_slice(
                    sample.buffer().unwrap().map_readable()?.as_slice(),
                ));
            }
            let stats = Arc::new(crate::stats::StreamStats::default());
            let (pipeline, input, image) = decoder_with_stats(true, stats.clone(), codec)?;
            let stall = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let entered_probe = entered.clone();
            let slow = stall.clone();
            pipeline
                .0
                .by_name("video_decoder")
                .unwrap()
                .static_pad("sink")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    if slow.load(Ordering::Relaxed) {
                        entered_probe.store(true, Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(400));
                    }
                    gst::PadProbeReturn::Ok
                });
            let origin = moq_net::Origin::random().produce();
            let mut broadcast =
                origin.create_broadcast("backlog", moq_net::broadcast::Route::new())?;
            let mut track = broadcast.create_track("video", moq_net::track::Info::default())?;
            let subscriber = track.subscribe(None);
            let reader_stats = stats.clone();
            let task = tokio::spawn(async move {
                receive_video_inner(
                    subscriber,
                    input,
                    Arc::new(AtomicU32::new(0)),
                    reader_stats,
                    None,
                    None,
                )
                .await
            });
            let mut old = track.create_group(moq_net::group::Info { sequence: 1 })?;
            old.write_frame(moq_net::Timestamp::now(), frames[0].clone())?;
            let deadline = Instant::now() + Duration::from_secs(3);
            while !entered.load(Ordering::Relaxed) {
                ensure!(Instant::now() < deadline, "test stall was not entered");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            for bytes in &frames[1..3] {
                old.write_frame(moq_net::Timestamp::now(), bytes.clone())?;
            }
            // Exercise the age limit while well below byte/frame limits.
            tokio::time::sleep(Duration::from_millis(180)).await;
            old.write_frame(moq_net::Timestamp::now(), frames[3].clone())?;
            old.finish()?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while stats.decoder_recoveries.load(Ordering::Relaxed) == 0 {
                ensure!(
                    Instant::now() < deadline,
                    "backlog did not recover for {codec:?}"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            stall.store(false, Ordering::Relaxed);
            // Publish only a keyframe from a fresh group, not the abandoned GOP's
            // dependent frames. Recovery must produce output without an EOS drain.
            let mut fresh = track.create_group(moq_net::group::Info { sequence: 2 })?;
            fresh.write_frame(moq_net::Timestamp::now(), frames[0].clone())?;
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if image
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|frame| frame.video_group == Some(2))
                {
                    break;
                }
                ensure!(
                    Instant::now() < deadline,
                    "no fresh frame after {codec:?} recovery"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(stats.snapshot().decode_us < 250_000);
            assert!(stats.snapshot().queue_us > 0);
            assert!(stats.snapshot().decoder_us > 0);
            assert!(stats.snapshot().conversion_us > 0);
            task.abort();
            let _ = task.await;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires FFmpeg software codecs"]
    async fn direct_decode_error_recovers_at_next_group_without_ending_session() -> Result<()> {
        gst::init()?;
        let codec = VideoCodec::H264;
        let encoder = Pipeline(gst::parse::launch(&format!(
            "videotestsrc num-buffers=4 ! video/x-raw,format=I420,width=320,height=180,framerate=30/1 ! {} ! {} config-interval=-1 ! {},stream-format=byte-stream,alignment=au ! appsink name=out sync=false",
            encoder_fragment(EncoderKind::Software, 30, 1000, codec), parser(codec), compressed_caps(codec)
        ))?.downcast::<gst::Pipeline>().unwrap());
        let output = encoder
            .0
            .by_name("out")
            .unwrap()
            .downcast::<AppSink>()
            .unwrap();
        encoder.0.set_state(gst::State::Playing)?;
        let keyframe = output
            .try_pull_sample(gst::ClockTime::from_seconds(3))
            .context("encoder stalled")?;
        let keyframe =
            bytes::Bytes::copy_from_slice(keyframe.buffer().unwrap().map_readable()?.as_slice());
        let stats = Arc::new(crate::stats::StreamStats::default());
        let (pipeline, input, image) =
            ffmpeg_media::decoder(true, stats.clone(), codec.into(), false, false, None)?;

        // A buffer the callback cannot process must be counted, not fatal.
        input.push_buffer(gst::Buffer::from_slice(keyframe.clone()))?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while stats.decode_errors.load(Ordering::Relaxed) == 0 {
            pipeline.error()?;
            ensure!(Instant::now() < deadline, "decode error was not counted");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        pipeline.error()?;

        let origin = moq_net::Origin::random().produce();
        let mut broadcast = origin.create_broadcast("errors", moq_net::broadcast::Route::new())?;
        let mut track = broadcast.create_track("video", moq_net::track::Info::default())?;
        let subscriber = track.subscribe(None);
        let reader_stats = stats.clone();
        let task = tokio::spawn(async move {
            receive_video_inner(
                subscriber,
                input,
                Arc::new(AtomicU32::new(0)),
                reader_stats,
                None,
                None,
            )
            .await
        });
        let mut damaged = track.create_group(moq_net::group::Info { sequence: 1 })?;
        damaged.write_frame(moq_net::Timestamp::now(), keyframe.clone())?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while image
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|frame| frame.video_group != Some(1))
        {
            ensure!(Instant::now() < deadline, "first group did not decode");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Mid-GOP failure: the next frame of the same group must trigger a reset.
        stats.decode_errors.fetch_add(1, Ordering::Relaxed);
        damaged.write_frame(moq_net::Timestamp::now(), keyframe.clone())?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while stats.decoder_recoveries.load(Ordering::Relaxed) == 0 {
            ensure!(!task.is_finished(), "receiver ended after a decode error");
            ensure!(
                Instant::now() < deadline,
                "decode error did not trigger recovery"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(stats.skipped_groups.load(Ordering::Relaxed) >= 1);
        let mut fresh = track.create_group(moq_net::group::Info { sequence: 2 })?;
        fresh.write_frame(moq_net::Timestamp::now(), keyframe)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while image
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|frame| frame.video_group != Some(2))
        {
            pipeline.error()?;
            ensure!(!task.is_finished(), "receiver ended during recovery");
            ensure!(
                Instant::now() < deadline,
                "no frame after decode error recovery"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        task.abort();
        let _ = task.await;
        Ok(())
    }

    #[tokio::test]
    async fn reordered_old_group_does_not_cancel_partial_frame() -> Result<()> {
        let origin = moq_net::Origin::random().produce();
        let mut broadcast = origin.create_broadcast("test", moq_net::broadcast::Route::new())?;
        let mut producer = broadcast.create_track("video", moq_net::track::Info::default())?;
        let mut subscriber = producer.subscribe(None);
        let mut latest = producer.create_group(moq_net::group::Info { sequence: 2 })?;
        let mut frame = latest.create_frame(moq_net::frame::Info {
            size: 6,
            timestamp: moq_net::Timestamp::now(),
        })?;
        frame.write(bytes::Bytes::from_static(b"abc"))?;
        let mut current = Some(subscriber.recv_group().await?.context("missing group")?);
        let read = next_media_event(&mut subscriber, &mut current, Some(2), 1024);
        tokio::pin!(read);
        assert!(read.as_mut().now_or_never().is_none());
        let mut old = producer.create_group(moq_net::group::Info { sequence: 1 })?;
        old.write_frame(moq_net::Timestamp::now(), bytes::Bytes::from_static(b"old"))?;
        old.finish()?;
        assert!(read.as_mut().now_or_never().is_none());
        frame.write(bytes::Bytes::from_static(b"def"))?;
        frame.finish()?;
        match tokio::time::timeout(Duration::from_secs(1), read).await?? {
            MediaEvent::Frame(Ok(Some((_, _, bytes)))) => assert_eq!(bytes.as_ref(), b"abcdef"),
            _ => anyhow::bail!("partial frame was lost after older group arrived"),
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires GStreamer video plugins; run inside nix develop"]
    fn selected_encoder_produces_decodable_video_and_updates_bitrate() -> Result<()> {
        gst::init()?;
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            for requested in std::iter::once(EncoderKind::Auto).chain(TEST_ENCODERS) {
                if !matches!(requested, EncoderKind::Auto)
                    && !test_encoder_available(requested, codec)
                {
                    continue;
                }
                let kind = select_encoder(requested, 640, 480, 30, 1_000, codec)?;
                eprintln!("actual selected encoder: {kind:?}");
                let format = encoder_pixel_format(kind, codec);
                let decoder = match codec {
                    VideoCodec::H264 => "avdec_h264",
                    _ => "avdec_h265",
                };
                let pipeline = Pipeline(gst::parse::launch(&format!(
            "videotestsrc is-live=true ! video/x-raw,format={format},width=640,height=480,framerate=30/1 ! {} ! {} ! {decoder} ! appsink name=decoded sync=false max-buffers=2 drop=true",
            encoder_fragment(kind, 30, 1_000, codec), parser(codec)
        ))?.downcast::<gst::Pipeline>().unwrap());
                let sink = pipeline
                    .0
                    .by_name("decoded")
                    .unwrap()
                    .downcast::<AppSink>()
                    .unwrap();
                pipeline.0.set_state(gst::State::Playing)?;
                assert!(
                    sink.try_pull_sample(gst::ClockTime::from_seconds(3))
                        .is_some()
                );
                // Respect the installed plugin's advertised live mutation support.
                // QSV 1.26 and some VA drivers do not advertise this capability.
                let supports_live_bitrate = pipeline
                    .0
                    .by_name("video_encoder")
                    .unwrap()
                    .find_property("bitrate")
                    .unwrap()
                    .flags()
                    .contains(gst::PARAM_FLAG_MUTABLE_PLAYING);
                if supports_live_bitrate {
                    pipeline.set_video_bitrate(750)?;
                    assert_eq!(
                        pipeline
                            .0
                            .by_name("video_encoder")
                            .unwrap()
                            .property::<u32>("bitrate"),
                        750
                    );
                    assert!(
                        sink.try_pull_sample(gst::ClockTime::from_seconds(3))
                            .is_some()
                    );
                } else {
                    assert!(pipeline.set_video_bitrate(750).is_err());
                }
                pipeline.error()?;
            }
        }
        Ok(())
    }

    #[test]
    fn decoder_backlog_burst_recovers_without_halving_desktop_width() {
        // Replay a 100 Hz HEVC session with no additional network limit.
        // Seven resets, four quiet reports, then one more reset.
        let mut rate = BitrateController::new(25_819);
        let mut ladder = crate::congestion::Ladder::new(2428, 1366, 100, true, 25_819);
        let start = Instant::now();
        let mut steps = Vec::new();
        for second in 0..=45 {
            if second < 7 || second == 11 {
                rate.observe(150, 1);
            } else {
                rate.observe(0, 0);
            }
            if second == 11 {
                assert_eq!(rate.current(), 2583);
            }
            if let Some(step) = ladder.observe(start + Duration::from_secs(second), rate.current())
            {
                steps.push((step.width, step.fps));
            }
        }
        assert_eq!(steps, [(2428, 60), (1816, 60), (2428, 60), (2428, 100)]);
        assert_eq!(rate.current(), 25_819);
    }

    #[test]
    fn bitrate_recovery_requires_sustained_clean_feedback() {
        let mut rate = BitrateController::new(8_000);
        assert_eq!(rate.observe(100, 0), Some(6_000));
        for _ in 0..4 {
            assert_eq!(rate.observe(0, 0), None);
        }
        assert_eq!(rate.observe(0, 0), Some(6_400));
        assert_eq!(rate.observe(0, 0), Some(6_800));
        assert_eq!(rate.observe(0, 2), Some(5_100));
        assert_eq!(rate.observe(0, 0), None);
        for _ in 0..100 {
            rate.observe(1000, 10);
        }
        assert_eq!(rate.current, 500);
        for _ in 0..1000 {
            rate.observe(0, 0);
        }
        assert_eq!(rate.current, 8_000);
    }

    #[test]
    fn network_rate_cuts_on_queueing_delay_and_recovers_after_it_clears() {
        let start = Instant::now();
        let mut rate = NetworkRateController::new(4000, start);
        let ms = Duration::from_millis;
        let mut sent = 0;
        let mut at = |t: u64, rtt: u64, rate: &mut NetworkRateController| {
            sent += 100;
            rate.observe(start + ms(t), ms(rtt), sent, 0)
        };
        // Steady 20 ms path: no change.
        for t in (0..2000).step_by(200) {
            assert_eq!(at(t, 20, &mut rate), None);
        }
        // Queue builds: RTT +60 ms. Cut at once, but at most every 400 ms.
        assert_eq!(at(2000, 80, &mut rate), Some(3000));
        assert_eq!(at(2200, 90, &mut rate), None);
        assert_eq!(at(2400, 90, &mut rate), Some(2250));
        // Queue drains: wait a clean second, then probe upward each second.
        assert_eq!(at(2600, 21, &mut rate), None);
        assert_eq!(at(3200, 21, &mut rate), None);
        let raised = at(3400, 21, &mut rate).expect("probe after a clean second");
        assert!(raised > 2250 && raised < 3000);
        assert_eq!(
            at(3600, 21, &mut rate),
            None,
            "probes at most once a second"
        );
        let mut t = 3600;
        while rate.current() < 4000 {
            t += 200;
            at(t, 20, &mut rate);
            assert!(t < 12_000, "did not return to the ceiling");
        }
        assert_eq!(rate.current(), 4000);
    }

    #[test]
    fn network_rate_ignores_light_random_loss_but_cuts_on_heavy_loss() {
        let start = Instant::now();
        let mut rate = NetworkRateController::new(4000, start);
        let ms = Duration::from_millis;
        rate.observe(start, ms(20), 0, 0);
        // 3% loss with a flat RTT is radio noise, not congestion.
        assert_eq!(rate.observe(start + ms(200), ms(20), 100, 3), None);
        // 25% loss is treated as overload even without RTT growth.
        assert_eq!(rate.observe(start + ms(400), ms(20), 200, 28), Some(3000));
    }

    #[test]
    fn network_rate_respects_low_ceiling_and_floor() {
        let start = Instant::now();
        let mut rate = NetworkRateController::new(400, start);
        let ms = Duration::from_millis;
        rate.observe(start, ms(10), 0, 0);
        for step in 1..20 {
            rate.observe(start + ms(step * 500), ms(200), step * 100, 0);
            assert!(rate.current() <= 400 && rate.current() >= 300);
        }
    }

    #[test]
    fn bitrate_never_exceeds_a_low_configured_cap() {
        let mut rate = BitrateController::new(200);
        assert_eq!(rate.observe(1000, 10), None);
        assert_eq!(rate.current, 200);
    }

    #[test]
    fn bitrate_controller_has_no_implicit_eight_megabit_cap() {
        for ceiling in [20_000, 40_000, 100_000] {
            let mut rate = BitrateController::new(ceiling);
            assert_eq!(rate.current, ceiling);
            assert_eq!(rate.observe(100, 0), Some(ceiling * 3 / 4));
            for _ in 0..100 {
                rate.observe(0, 0);
            }
            assert_eq!(rate.current, ceiling);
        }
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            for kind in TEST_ENCODERS {
                assert!(encoder_fragment(kind, 60, 40_000, codec).contains("bitrate=40000"));
            }
        }
    }

    #[test]
    #[ignore = "requires GStreamer x264/x265 encoder plugins"]
    fn software_encoder_retains_targets_above_eight_megabits() -> Result<()> {
        gst::init()?;
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            for target in [20_000, 40_000] {
                let pipeline = Pipeline(gst::parse::launch(&format!(
                    "videotestsrc is-live=true ! video/x-raw,format=I420,width=640,height=360,framerate=30/1 ! {} ! appsink name=encoded sync=false max-buffers=1 drop=true",
                    encoder_fragment(EncoderKind::Software, 30, target, codec)
                ))?.downcast::<gst::Pipeline>().unwrap());
                assert_eq!(pipeline.video_bitrate()?, target);
                let sink = pipeline
                    .0
                    .by_name("encoded")
                    .unwrap()
                    .downcast::<AppSink>()
                    .unwrap();
                pipeline.0.set_state(gst::State::Playing)?;
                assert!(
                    sink.try_pull_sample(gst::ClockTime::from_seconds(3))
                        .is_some()
                );
                assert_eq!(pipeline.video_bitrate()?, target);
                let mutable = pipeline
                    .0
                    .by_name("video_encoder")
                    .unwrap()
                    .find_property("bitrate")
                    .unwrap()
                    .flags()
                    .contains(gst::PARAM_FLAG_MUTABLE_PLAYING);
                if mutable {
                    let replacement = if target == 20_000 { 40_000 } else { 20_000 };
                    pipeline.set_video_bitrate(replacement)?;
                    assert_eq!(pipeline.video_bitrate()?, replacement);
                    assert!(
                        sink.try_pull_sample(gst::ClockTime::from_seconds(3))
                            .is_some()
                    );
                }
                pipeline.error()?;
            }
        }
        Ok(())
    }
}
