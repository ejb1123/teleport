//! Opt-in desktop audio: explicitly selected PulseAudio/PipeWire monitor only.
//! Each 10 ms Opus packet is independently delivered so stale audio is discarded.
//!
//! The client's microphone (G20, `teleport client --mic`) travels the other
//! way the same way: 10 ms voice-tuned Opus packets, one per MoQ group, played
//! on the host with the same sequence-timed playout into a virtual source
//! (`crate::virtual_mic`).
use crate::{
    media::Pipeline,
    protocol::{AudioFormat, AudioSettings},
};
use anyhow::{Context, Result, ensure};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app::{AppSink, AppSrc};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// Legacy stereo tracks are always stereo, including on shared sessions.
const OPUS_INPUT: &str =
    "audio/x-opus,rate=48000,channels=2,channel-mapping-family=0 ! opusdec name=opus plc=true";
const PCM_INPUT: &str = "audio/x-raw,format=S16LE,rate=48000,channels=2,layout=interleaved";
/// Microphone audio: 48 kHz mono Opus (voice mode, in-band FEC).
#[cfg(target_os = "linux")]
const MICROPHONE_INPUT: &str =
    "audio/x-opus,rate=48000,channels=1,channel-mapping-family=0 ! opusdec name=opus plc=true";
/// The echo probe in the desktop audio player that the microphone's echo
/// canceller reads (`webrtcechoprobe`/`webrtcdsp` find each other by name
/// within one process).
const ECHO_PROBE: &str = "teleport_echo_probe";

/// A PulseAudio/PipeWire device name: no launch syntax, no quoting.
fn valid_device_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 512
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-:".contains(&c))
}

#[cfg(target_os = "linux")]
fn capture_description(source: &str) -> Result<String> {
    // Do not accept arbitrary launch syntax or silently record the microphone.
    if source == "test" {
        return Ok("audiotestsrc is-live=true wave=sine volume=0.05".into());
    }
    ensure!(
        source.ends_with(".monitor") && valid_device_name(source),
        "audio source must be an explicit PulseAudio/PipeWire .monitor name (use pactl list short sources), or test"
    );
    Ok(format!(
        "pulsesrc device={source} provide-clock=false buffer-time=20000 latency-time=10000"
    ))
}

/// Publish every encoded packet from `sink` as its own MoQ group (one 10 ms
/// packet per group, so a late one never holds up the next). Codec headers
/// are skipped: the receiver knows the format. Nothing is sent while `muted`.
pub(crate) fn publish_packets(
    sink: &AppSink,
    mut track: moq_net::track::Producer,
    muted: Option<Arc<AtomicBool>>,
) {
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                if buffer.flags().contains(gst::BufferFlags::HEADER)
                    || muted
                        .as_ref()
                        .is_some_and(|muted| muted.load(Ordering::Relaxed))
                {
                    return Ok(gst::FlowSuccess::Ok);
                }
                let bytes = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                let mut group = track.append_group().map_err(|_| gst::FlowError::Error)?;
                group
                    .write_frame(
                        moq_net::Timestamp::now(),
                        bytes::Bytes::copy_from_slice(bytes.as_slice()),
                    )
                    .map_err(|_| gst::FlowError::Error)?;
                group.finish().map_err(|_| gst::FlowError::Error)?;
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
}

fn launch(description: &str) -> Result<Pipeline> {
    Ok(Pipeline(
        gst::parse::launch(description)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow::anyhow!("not a pipeline"))?,
    ))
}

/// Canonical GStreamer speaker positions. Both layouts include the rear
/// pair. 7.1 adds side left/right (0xc00).
fn raw_caps(channels: u8) -> &'static str {
    match channels {
        6 => {
            "audio/x-raw,format=S16LE,rate=48000,channels=6,layout=interleaved,channel-mask=(bitmask)0x3f"
        }
        8 => {
            "audio/x-raw,format=S16LE,rate=48000,channels=8,layout=interleaved,channel-mask=(bitmask)0xc3f"
        }
        _ => PCM_INPUT,
    }
}

#[cfg(target_os = "linux")]
fn encoded_output(settings: AudioSettings, name: &str) -> String {
    let encode = match settings.format {
        AudioFormat::Opus => format!(
            "opusenc bitrate={} frame-size=10 audio-type=restricted-lowdelay ! ",
            settings.bitrate * 1000
        ),
        AudioFormat::Pcm => String::new(),
    };
    format!("{encode}appsink name={name} sync=false max-buffers=4 drop=false")
}

/// Capture the monitor once. When surround is requested, downmix a second
/// branch for stereo clients joining the same session. The original tracks
/// never carry a multistream Opus packet or a wider PCM frame.
#[cfg(target_os = "linux")]
pub fn capture(
    source: &str,
    settings: AudioSettings,
    stereo: moq_net::track::Producer,
    surround: Option<moq_net::track::Producer>,
) -> Result<Pipeline> {
    settings.validate()?;
    ensure!(
        surround.is_some() == (settings.channels > 2),
        "missing or unexpected surround track"
    );
    let source = capture_description(source)?;
    let stereo_settings = AudioSettings {
        channels: 2,
        ..settings
    };
    let stereo_out = encoded_output(stereo_settings, "encoded_audio");
    let output = if surround.is_some() {
        let surround_out = encoded_output(settings, "encoded_surround");
        let queue =
            "queue max-size-time=40000000 max-size-buffers=0 max-size-bytes=0 leaky=downstream";
        format!(
            "tee name=layout layout. ! {queue} ! {surround_out} layout. ! {queue} ! audioconvert ! {PCM_INPUT} ! {stereo_out}"
        )
    } else {
        stereo_out
    };
    let pipeline = launch(&format!(
        "{source} ! audioconvert ! audioresample ! {} ! {output}",
        raw_caps(settings.channels)
    ))?;
    let attach = |name, track, settings: AudioSettings| {
        let sink = pipeline
            .0
            .by_name(name)
            .unwrap()
            .downcast::<AppSink>()
            .unwrap();
        match settings.format {
            AudioFormat::Opus => publish_packets(&sink, track, None),
            AudioFormat::Pcm => publish_pcm(&sink, track, settings.pcm_frame_bytes()),
        }
    };
    attach("encoded_audio", stereo, stereo_settings);
    if let Some(track) = surround {
        attach("encoded_surround", track, settings);
    }
    pipeline.0.set_state(gst::State::Playing)?;
    Ok(pipeline)
}

/// Cuts captured PCM, whatever its buffer sizes, into 10 ms frames
/// (480 interleaved samples per channel), one per MoQ group as for Opus.
#[cfg(target_os = "linux")]
struct PcmFramer {
    frame_bytes: usize,
    pending: Vec<u8>,
}

#[cfg(target_os = "linux")]
impl PcmFramer {
    fn new(frame_bytes: usize) -> Self {
        Self {
            frame_bytes,
            pending: Vec::new(),
        }
    }
    fn push(&mut self, bytes: &[u8]) -> Vec<bytes::Bytes> {
        self.pending.extend_from_slice(bytes);
        let whole = self.pending.len() / self.frame_bytes * self.frame_bytes;
        let frames = self.pending[..whole]
            .chunks_exact(self.frame_bytes)
            .map(bytes::Bytes::copy_from_slice)
            .collect();
        self.pending.drain(..whole);
        frames
    }
}

#[cfg(target_os = "linux")]
fn publish_pcm(sink: &AppSink, mut track: moq_net::track::Producer, frame_bytes: usize) {
    let mut framer = PcmFramer::new(frame_bytes);
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                let bytes = buffer.map_readable().map_err(|_| gst::FlowError::Error)?;
                for frame in framer.push(bytes.as_slice()) {
                    let mut group = track.append_group().map_err(|_| gst::FlowError::Error)?;
                    group
                        .write_frame(moq_net::Timestamp::now(), frame)
                        .map_err(|_| gst::FlowError::Error)?;
                    group.finish().map_err(|_| gst::FlowError::Error)?;
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
}

/// Raw Opus packets have no OpusHead on the wire. Reconstruct the family
/// 1 stream layout produced by opusenc for the negotiated speaker mask.
fn player_input(settings: AudioSettings) -> Result<&'static str> {
    settings.validate()?;
    Ok(match (settings.format, settings.channels) {
        (AudioFormat::Pcm, channels) => raw_caps(channels),
        (AudioFormat::Opus, 6) => {
            r#""audio/x-opus,rate=48000,channels=6,channel-mapping-family=1,stream-count=4,coupled-count=2,channel-mapping=(int)<0,4,1,2,3,5>" ! opusdec name=opus plc=true"#
        }
        (AudioFormat::Opus, 8) => {
            r#""audio/x-opus,rate=48000,channels=8,channel-mapping-family=1,stream-count=5,coupled-count=3,channel-mapping=(int)<0,6,1,2,3,4,5,7>" ! opusdec name=opus plc=true"#
        }
        (AudioFormat::Opus, _) => OPUS_INPUT,
    })
}

/// `--mic-device`: a PulseAudio/PipeWire source name, or `test` (a tone).
pub fn parse_mic_device(value: &str) -> Result<String, String> {
    if value == "test" || valid_device_name(value) {
        Ok(value.to_owned())
    } else {
        Err("expected a PulseAudio/PipeWire source name (pactl list short sources) or test".into())
    }
}

fn microphone_source(device: Option<&str>) -> Result<String> {
    let found = |name: &str| gst::ElementFactory::find(name).is_some();
    Ok(match device {
        Some("test") => "audiotestsrc is-live=true wave=sine freq=330 volume=0.2".into(),
        Some(name) => {
            ensure!(
                cfg!(target_os = "linux") && valid_device_name(name),
                "--mic-device names a PulseAudio/PipeWire source (Linux); elsewhere the default input is used"
            );
            format!(
                "pulsesrc device={name} provide-clock=false buffer-time=20000 latency-time=10000"
            )
        }
        None if cfg!(target_os = "linux") && found("pulsesrc") => {
            "pulsesrc provide-clock=false buffer-time=20000 latency-time=10000".into()
        }
        None if cfg!(target_os = "macos") && found("osxaudiosrc") => "osxaudiosrc".into(),
        None => "autoaudiosrc".into(),
    })
}

/// This client's microphone, captured and sent on `protocol::MICROPHONE_TRACK`.
pub struct Microphone {
    pipeline: Pipeline,
    muted: Arc<AtomicBool>,
    echo_cancel: bool,
}

impl Microphone {
    /// Capture `device` (the default input when `None`), optionally through
    /// WebRTC echo cancellation against the desktop audio this client plays
    /// (`decoder(true)`), and send 10 ms voice-tuned Opus packets.
    pub fn start(
        device: Option<&str>,
        echo_cancel: bool,
        muted: bool,
        track: moq_net::track::Producer,
    ) -> Result<Self> {
        let source = microphone_source(device)?;
        let echo_cancel = echo_cancel && gst::ElementFactory::find("webrtcdsp").is_some();
        // webrtcdsp works on 10 ms chunks of S16 or F32 audio; the probe
        // tells it what the speakers play, delay included. The lowest
        // suppression keeps the most near-end speech during double talk
        // (delay-agnostic mode suppressed it almost entirely); noise
        // suppression and gain control are left to the host application.
        let dsp = if echo_cancel {
            format!(
                "webrtcdsp probe={ECHO_PROBE} echo-cancel=true echo-suppression-level=low \
                 extended-filter=true noise-suppression=false gain-control=false \
                 high-pass-filter=true ! audioconvert ! "
            )
        } else {
            String::new()
        };
        let pipeline = launch(&format!(
            "{source} ! audioconvert ! audioresample \
             ! audio/x-raw,format=S16LE,rate=48000,channels=1,layout=interleaved ! {dsp}\
             opusenc bitrate=48000 frame-size=10 audio-type=voice bandwidth=fullband inband-fec=true packet-loss-percentage=2 \
             ! appsink name=encoded_microphone sync=false max-buffers=4 drop=false"
        ))?;
        let sink = pipeline
            .0
            .by_name("encoded_microphone")
            .unwrap()
            .downcast::<AppSink>()
            .unwrap();
        let muted = Arc::new(AtomicBool::new(muted));
        publish_packets(&sink, track, Some(muted.clone()));
        pipeline
            .0
            .set_state(gst::State::Playing)
            .context("microphone unavailable")?;
        Ok(Self {
            pipeline,
            muted,
            echo_cancel,
        })
    }

    pub fn error(&self) -> Result<()> {
        self.pipeline.error()
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    /// Muted, the microphone keeps running but sends nothing.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn echo_cancel(&self) -> bool {
        self.echo_cancel
    }
}

/// The desktop audio player. `echo_probe` lets a microphone cancel what it
/// plays (`Microphone::start` with echo cancellation).
pub fn decoder(echo_probe: bool, settings: AudioSettings) -> Result<(Pipeline, AppSrc)> {
    // pulsesink defaults to a 200 ms buffer; 40 ms keeps 4 packets queued
    // and cut measured playout latency by ~40 ms (docs/review-2026-10.md, M8).
    let sink = if cfg!(target_os = "linux") && gst::ElementFactory::find("pulsesink").is_some() {
        "pulsesink buffer-time=40000 latency-time=10000"
    } else {
        "autoaudiosink"
    };
    let sink = if echo_probe && gst::ElementFactory::find("webrtcechoprobe").is_some() {
        format!(
            "audioconvert ! audio/x-raw,format=S16LE,rate=48000,layout=interleaved \
             ! webrtcechoprobe name={ECHO_PROBE} ! {sink}"
        )
    } else {
        sink.to_owned()
    };
    decoder_with_sink(player_input(settings)?, &sink)
}

/// Play the client's microphone into the host's virtual microphone sink
/// (`crate::virtual_mic`), never anywhere else: PipeWire must not move the
/// stream to another device if that sink goes away.
#[cfg(target_os = "linux")]
pub fn microphone_player(sink: &str) -> Result<(Pipeline, AppSrc)> {
    ensure!(valid_device_name(sink), "invalid virtual microphone sink");
    let (pipeline, source) = build_decoder(
        MICROPHONE_INPUT,
        &format!(
            "audioconvert ! audio/x-raw,channels=2 ! pulsesink name=microphone_out device={sink} \
             buffer-time=40000 latency-time=10000"
        ),
    )?;
    pipeline.0.by_name("microphone_out").unwrap().set_property(
        "stream-properties",
        gst::Structure::builder("props")
            .field("node.dont-reconnect", "true")
            .field("node.dont-fallback", "true")
            .build(),
    );
    pipeline.0.set_state(gst::State::Playing)?;
    Ok((pipeline, source))
}

/// Decode without opening the client's audio device, while proving PCM delivery.
pub fn decoder_for_headless(
    settings: AudioSettings,
) -> Result<(
    Pipeline,
    AppSrc,
    std::sync::Arc<std::sync::atomic::AtomicU64>,
)> {
    use std::sync::atomic::AtomicU64;
    let (pipeline, source) = decoder_with_sink(
        player_input(settings)?,
        "appsink name=audio_pcm sync=false max-buffers=4 drop=true",
    )?;
    let sink = pipeline
        .0
        .by_name("audio_pcm")
        .unwrap()
        .downcast::<AppSink>()
        .unwrap();
    let counter = Arc::new(AtomicU64::new(0));
    let decoded = counter.clone();
    sink.set_callbacks(
        gstreamer_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if sample.buffer().is_some_and(|buffer| buffer.size() > 0) {
                    decoded.fetch_add(1, Ordering::Relaxed);
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    Ok((pipeline, source, counter))
}

fn decoder_with_sink(input: &str, sink: &str) -> Result<(Pipeline, AppSrc)> {
    let (pipeline, source) = build_decoder(input, sink)?;
    pipeline.0.set_state(gst::State::Playing)?;
    Ok((pipeline, source))
}

/// A stopped player for the 10 ms packets `receive` pushes; `input` is
/// their caps and decoder.
fn build_decoder(input: &str, sink: &str) -> Result<(Pipeline, AppSrc)> {
    let pipeline = launch(&format!(
        "appsrc name=audio_in is-live=true format=time max-bytes=65536 block=false caps={input} \
        ! audioconvert ! audioresample ! volume name=audio_volume \
        ! queue max-size-time=100000000 max-size-buffers=0 max-size-bytes=0 leaky=downstream ! {sink}"
    ))?;
    let source = pipeline
        .0
        .by_name("audio_in")
        .unwrap()
        .downcast::<AppSrc>()
        .unwrap();
    Ok((pipeline, source))
}

const PACKET: Duration = Duration::from_millis(10);
/// How early the latest packet of a window should arrive before its slot.
const SLACK: Duration = Duration::from_millis(2);
/// Lateness the sink absorbs (its own buffering); later packets move playout.
const LATE: Duration = Duration::from_millis(10);
/// A packet this far ahead of its slot (sender clock drift) restarts playout.
const AHEAD: Duration = Duration::from_millis(100);
/// Longest gap concealed by Opus PLC; longer gaps start over.
const MAX_CONCEALED: Duration = Duration::from_millis(100);
/// Packets per adaptation window: if every packet in one arrived early by
/// more than SLACK, playout moves earlier by the excess.
const WINDOW: u32 = 200;

/// Adaptive playout timing for 10 ms packets, one per MoQ group: packet n
/// plays 10 ms after packet n - 1. A late packet moves playout later by its
/// lateness at once (the hole is concealed); playout moves earlier again once
/// a whole window arrived early. Network and capture jitter then cost a
/// steady delay instead of clipped or resynchronised audio, and a missing
/// sequence number leaves a hole that Opus conceals.
#[derive(Default)]
struct Timeline {
    /// Sequence and pts of a reference packet, and of the last one played.
    anchor: Option<(u64, Duration)>,
    last: Option<(u64, Duration)>,
    /// Packets in this window, and the least time any arrived before its slot.
    window: u32,
    min_early: Option<Duration>,
    /// The next packet starts a moved timeline.
    resync: bool,
}

#[derive(Debug, PartialEq)]
enum Playout {
    Play {
        pts: Duration,
        /// Playout moved (first packet, a late packet, drift or a long gap).
        discont: bool,
        /// Audio missing before this packet: (pts, duration) to conceal.
        conceal: Option<(Duration, Duration)>,
    },
    Drop,
}

impl Timeline {
    fn packet(&mut self, sequence: u64, now: Duration) -> Playout {
        let (Some((first, start)), Some((last, last_pts))) = (self.anchor, self.last) else {
            return self.restart(sequence, now);
        };
        if sequence <= last {
            return Playout::Drop;
        }
        let mut pts = start + PACKET * (sequence - first) as u32;
        let mut discont = std::mem::take(&mut self.resync);
        if pts + LATE < now {
            let shift = now + SLACK - pts;
            self.anchor = Some((first, start + shift));
            pts += shift;
            discont = true;
        } else if pts > now + AHEAD {
            return self.restart(sequence, now);
        }
        let hole = pts.saturating_sub(last_pts + PACKET);
        if hole > MAX_CONCEALED {
            return self.restart(sequence, now);
        }
        self.last = Some((sequence, pts));
        let early = pts.saturating_sub(now);
        self.min_early = Some(self.min_early.map_or(early, |least| least.min(early)));
        self.window += 1;
        if self.window == WINDOW {
            if let Some(excess) = self.min_early.and_then(|least| least.checked_sub(SLACK))
                && !excess.is_zero()
            {
                // Later packets play earlier; the sink drops the overlap once.
                // (Saturating: the pipeline clock may have started recently.)
                let (first, start) = self.anchor.unwrap();
                self.anchor = Some((first, start.saturating_sub(excess)));
                self.resync = true;
            }
            self.window = 0;
            self.min_early = None;
        }
        Playout::Play {
            pts,
            discont,
            conceal: (!hole.is_zero()).then_some((last_pts + PACKET, hole)),
        }
    }

    fn restart(&mut self, sequence: u64, now: Duration) -> Playout {
        let pts = now + SLACK;
        *self = Self {
            anchor: Some((sequence, pts)),
            last: Some((sequence, pts)),
            ..Self::default()
        };
        Playout::Play {
            pts,
            discont: true,
            conceal: None,
        }
    }
}

pub async fn receive(
    mut track: moq_net::track::Subscriber,
    source: AppSrc,
    settings: AudioSettings,
) -> Result<()> {
    let mut sequence = None;
    let mut current: Option<moq_net::group::Consumer> = None;
    let mut timeline = Timeline::default();
    settings.validate()?;
    let limit = match settings.format {
        AudioFormat::Pcm => settings.pcm_frame_bytes(),
        AudioFormat::Opus => 4096,
    };
    loop {
        match crate::media::next_media_event(&mut track, &mut current, sequence, limit).await? {
            crate::media::MediaEvent::Group(next) => {
                sequence = Some(next.sequence);
                current = Some(next);
            }
            crate::media::MediaEvent::Frame(packet) => {
                current = None;
                let Ok(Some((_, _, bytes))) = packet else {
                    continue;
                };
                // A malformed PCM frame is dropped and concealed like a lost one.
                if settings.format == AudioFormat::Pcm && bytes.len() != limit {
                    continue;
                }
                ensure!(
                    source.current_level_bytes() < 65536,
                    "audio decoder is not keeping up"
                );
                let mut buffer = gst::Buffer::from_slice(bytes);
                let buffer_mut = buffer.get_mut().unwrap();
                buffer_mut.set_duration(gst::ClockTime::from_mseconds(10));
                // Before the pipeline runs there is no clock: play at once.
                if let (Some(now), Some(sequence)) = (source.current_running_time(), sequence) {
                    match timeline.packet(sequence, Duration::from_nanos(now.nseconds())) {
                        Playout::Drop => continue,
                        Playout::Play {
                            pts,
                            discont,
                            conceal,
                        } => {
                            if let Some((at, duration)) = conceal {
                                // A GAP event (not a timestamp hole) makes opusdec run PLC;
                                // with PCM the sink plays silence.
                                source.send_event(
                                    gst::event::Gap::builder(clock_time(at))
                                        .duration(clock_time(duration))
                                        .build(),
                                );
                            }
                            buffer_mut.set_pts(clock_time(pts));
                            if discont {
                                buffer_mut.set_flags(gst::BufferFlags::DISCONT);
                            }
                        }
                    }
                }
                source.push_buffer(buffer)?;
            }
        }
    }
}

fn clock_time(duration: Duration) -> gst::ClockTime {
    gst::ClockTime::from_nseconds(duration.as_nanos() as u64)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use anyhow::Context;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn steady_packets_play_back_to_back_and_holes_are_concealed() {
        let mut timeline = Timeline::default();
        assert_eq!(
            timeline.packet(7, ms(1000)),
            Playout::Play {
                pts: ms(1002),
                discont: true,
                conceal: None
            }
        );
        // Arrival jitter within the sink's buffering does not move playout.
        assert_eq!(
            timeline.packet(8, ms(1015)),
            Playout::Play {
                pts: ms(1012),
                discont: false,
                conceal: None
            }
        );
        // Packet 9 never came: its slot is concealed, 10 keeps its own.
        assert_eq!(
            timeline.packet(10, ms(1030)),
            Playout::Play {
                pts: ms(1032),
                discont: false,
                conceal: Some((ms(1022), ms(10)))
            }
        );
        assert_eq!(timeline.packet(10, ms(1031)), Playout::Drop);
        assert_eq!(timeline.packet(9, ms(1031)), Playout::Drop);
    }

    #[test]
    fn late_packets_move_playout_later_and_early_windows_move_it_back() {
        let mut timeline = Timeline::default();
        timeline.packet(0, ms(0));
        // 30 ms late: play it now (plus slack) and conceal the gap before it.
        assert_eq!(
            timeline.packet(1, ms(42)),
            Playout::Play {
                pts: ms(44),
                discont: true,
                conceal: Some((ms(12), ms(32)))
            }
        );
        // Then every packet arrives 12 ms early. Packet 1 (2 ms early) is in
        // the first window; after the second, playout moves 10 ms back.
        let mut now = ms(32);
        for sequence in 2..=2 * u64::from(WINDOW) {
            now += PACKET;
            assert!(matches!(
                timeline.packet(sequence, now),
                Playout::Play { discont: false, .. }
            ));
        }
        let next = 2 * u64::from(WINDOW) + 1;
        assert_eq!(
            timeline.packet(next, now + PACKET),
            Playout::Play {
                pts: now + PACKET + ms(2),
                discont: true,
                conceal: None
            }
        );
        // A long silence starts over.
        assert_eq!(
            timeline.packet(next + 30, now + ms(400)),
            Playout::Play {
                pts: now + ms(402),
                discont: true,
                conceal: None
            }
        );
    }

    #[test]
    fn moving_earlier_right_after_the_clock_started_does_not_underflow() {
        let mut timeline = Timeline::default();
        timeline.packet(0, ms(0));
        // A burst: the next packets all arrive 90 ms before their slots.
        for sequence in 1..=2 * u64::from(WINDOW) + 1 {
            let now = (PACKET * sequence as u32).saturating_sub(ms(90));
            assert!(matches!(
                timeline.packet(sequence, now),
                Playout::Play { .. }
            ));
        }
    }

    #[test]
    #[ignore = "requires GStreamer Opus plugins; run inside nix develop"]
    fn gap_events_are_concealed_by_opus_plc() -> Result<()> {
        gst::init()?;
        let encoder = Pipeline(gst::parse::launch(
            "audiotestsrc num-buffers=20 samplesperbuffer=480 ! audio/x-raw,rate=48000,channels=2 ! opusenc frame-size=10 audio-type=restricted-lowdelay ! appsink name=packets sync=false"
        )?.downcast::<gst::Pipeline>().unwrap());
        let packets = encoder
            .0
            .by_name("packets")
            .unwrap()
            .downcast::<AppSink>()
            .unwrap();
        let (decoder, source) = decoder_with_sink(OPUS_INPUT, "appsink name=pcm sync=false")?;
        encoder.0.set_state(gst::State::Playing)?;
        let mut index = 0;
        while let Some(sample) = packets.try_pull_sample(gst::ClockTime::from_seconds(2)) {
            let buffer = sample.buffer().unwrap();
            if buffer.flags().contains(gst::BufferFlags::HEADER) {
                continue;
            }
            let pts = clock_time(PACKET * index);
            index += 1;
            if index == 6 {
                // As `receive` does for a missing sequence number.
                source.send_event(
                    gst::event::Gap::builder(pts)
                        .duration(clock_time(PACKET))
                        .build(),
                );
                continue;
            }
            let mut packet = gst::Buffer::from_slice(buffer.map_readable()?.as_slice().to_vec());
            let packet_mut = packet.get_mut().unwrap();
            packet_mut.set_pts(pts);
            packet_mut.set_duration(clock_time(PACKET));
            source.push_buffer(packet)?;
        }
        source.end_of_stream()?;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let decoded = || -> Result<gst::Structure> {
            Ok(decoder
                .0
                .by_name("opus")
                .context("opus decoder")?
                .property::<gst::Structure>("stats"))
        };
        while decoded()?.get::<u64>("num-pushed")? < u64::from(index) - 1 {
            ensure!(std::time::Instant::now() < deadline, "packets not decoded");
            std::thread::sleep(Duration::from_millis(10));
        }
        let stats = decoded()?;
        ensure!(
            stats.get::<u64>("plc-num-samples")? == 480,
            "lost packet not concealed: {stats}"
        );
        Ok(())
    }

    #[test]
    fn pcm_is_cut_into_whole_10_ms_frames() {
        const FRAME: usize = crate::protocol::PCM_FRAME_BYTES;
        let mut framer = PcmFramer::new(FRAME);
        let audio: Vec<u8> = (0..FRAME * 3 + 100).map(|i| i as u8).collect();
        // Capture buffers of any size: 1000 bytes, then the rest.
        let mut frames = framer.push(&audio[..1000]);
        assert!(frames.is_empty());
        frames.extend(framer.push(&audio[1000..]));
        assert_eq!(frames.len(), 3);
        assert!(frames.iter().all(|frame| frame.len() == FRAME));
        assert_eq!(frames.concat(), audio[..FRAME * 3]);
        // The 100-byte remainder starts the next frame.
        let next = framer.push(&audio[..FRAME - 100]);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0][..100], audio[FRAME * 3..]);
    }

    #[test]
    fn surround_pcm_is_framed_across_arbitrary_capture_boundaries() {
        for channels in [6, 8] {
            let settings = AudioSettings {
                format: AudioFormat::Pcm,
                channels,
                ..Default::default()
            };
            let len = settings.pcm_frame_bytes();
            let mut framer = PcmFramer::new(len);
            let input = (0..len * 5).map(|n| n as u8).collect::<Vec<_>>();
            let packets = input
                .chunks(1379)
                .flat_map(|bytes| framer.push(bytes))
                .collect::<Vec<_>>();
            assert_eq!(packets.len(), 5);
            assert!(packets.iter().all(|packet| packet.len() == len));
            assert_eq!(packets.concat(), input);
        }
    }

    #[tokio::test]
    #[ignore = "requires GStreamer Opus and audio test plugins"]
    async fn surround_and_legacy_stereo_round_trip_from_one_capture() -> Result<()> {
        gst::init()?;
        for format in [AudioFormat::Opus, AudioFormat::Pcm] {
            for channels in [6, 8] {
                let settings = AudioSettings {
                    format,
                    channels,
                    bitrate: 256,
                };
                let legacy = AudioSettings {
                    channels: 2,
                    ..settings
                };
                let mut broadcast = moq_net::broadcast::Info::new().produce();
                let stereo = broadcast.create_track(legacy.track(), None)?;
                let surround = broadcast.create_track(settings.track(), None)?;
                let subscribers = [
                    (settings, surround.subscribe(None)),
                    (legacy, stereo.subscribe(None)),
                ];
                let capture = capture("test", settings, stereo, Some(surround))?;
                for (layout, track) in subscribers {
                    let (decoder, source) = decoder_with_sink(
                        player_input(layout)?,
                        "appsink name=pcm sync=false max-buffers=4 drop=true",
                    )?;
                    let sink = decoder
                        .0
                        .by_name("pcm")
                        .unwrap()
                        .downcast::<AppSink>()
                        .unwrap();
                    let receiver = tokio::spawn(receive(track, source, layout));
                    let sample = tokio::time::timeout(Duration::from_secs(3), async {
                        loop {
                            if let Some(sample) = sink.try_pull_sample(gst::ClockTime::ZERO) {
                                return sample;
                            }
                            tokio::time::sleep(ms(5)).await;
                        }
                    })
                    .await;
                    receiver.abort();
                    capture.error()?;
                    decoder.error()?;
                    let sample =
                        sample.with_context(|| format!("no output for {}", layout.label()))?;
                    let caps = sample
                        .caps()
                        .context("no decoded caps")?
                        .structure(0)
                        .unwrap();
                    assert_eq!(caps.get::<i32>("channels")?, i32::from(layout.channels));
                    assert_eq!(caps.get::<i32>("rate")?, 48_000);
                    if layout.channels > 2 {
                        let mask = caps.get::<gst::Bitmask>("channel-mask")?;
                        assert_eq!(mask.0, if layout.channels == 6 { 0x3f } else { 0xc3f });
                    }
                    let buffer = sample.buffer().context("no decoded data")?;
                    assert_eq!(buffer.size(), layout.pcm_frame_bytes());
                    assert!(buffer.map_readable()?.iter().any(|byte| *byte != 0));
                }
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires GStreamer plugins; run inside nix develop"]
    fn pcm_frames_pass_the_player_around_a_gap() -> Result<()> {
        gst::init()?;
        let (decoder, source) = decoder_with_sink(PCM_INPUT, "appsink name=pcm sync=false")?;
        let pcm = decoder
            .0
            .by_name("pcm")
            .unwrap()
            .downcast::<AppSink>()
            .unwrap();
        for index in 0..5_u32 {
            let at = clock_time(PACKET * index);
            if index == 2 {
                source.send_event(
                    gst::event::Gap::builder(at)
                        .duration(clock_time(PACKET))
                        .build(),
                );
                continue;
            }
            let mut frame = gst::Buffer::from_slice(vec![1_u8; crate::protocol::PCM_FRAME_BYTES]);
            let frame_mut = frame.get_mut().unwrap();
            frame_mut.set_pts(at);
            frame_mut.set_duration(clock_time(PACKET));
            source.push_buffer(frame)?;
        }
        source.end_of_stream()?;
        let mut bytes = 0;
        while let Some(sample) = pcm.try_pull_sample(gst::ClockTime::from_seconds(2)) {
            bytes += sample.buffer().unwrap().size();
        }
        assert_eq!(bytes, crate::protocol::PCM_FRAME_BYTES * 4);
        Ok(())
    }

    #[test]
    fn refuses_microphones_and_pipeline_injection() {
        assert!(capture_description("alsa_output.pci-0000_00_1f.3.analog-stereo.monitor").is_ok());
        for source in [
            "",
            "default",
            "alsa_input.mic",
            "x.monitor ! filesink location=/tmp/evil",
            "x\".monitor",
        ] {
            assert!(capture_description(source).is_err());
        }
    }

    #[test]
    #[ignore = "requires GStreamer Opus plugins; run inside nix develop"]
    fn raw_opus_packets_decode_without_external_headers() -> Result<()> {
        gst::init()?;
        let encoder = Pipeline(gst::parse::launch(
            "audiotestsrc num-buffers=20 ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 ! opusenc frame-size=10 audio-type=restricted-lowdelay ! appsink name=packets sync=false"
        )?.downcast::<gst::Pipeline>().unwrap());
        let packets = encoder
            .0
            .by_name("packets")
            .unwrap()
            .downcast::<AppSink>()
            .unwrap();
        let (decoder, source) = decoder_with_sink(OPUS_INPUT, "appsink name=pcm sync=false")?;
        let pcm = decoder
            .0
            .by_name("pcm")
            .unwrap()
            .downcast::<AppSink>()
            .unwrap();
        encoder.0.set_state(gst::State::Playing)?;
        for _ in 0..10 {
            let sample = packets
                .try_pull_sample(gst::ClockTime::from_seconds(2))
                .context("no Opus packet")?;
            let bytes = sample.buffer().unwrap().map_readable()?;
            let mut packet = gst::Buffer::from_slice(bytes.as_slice().to_vec());
            packet
                .get_mut()
                .unwrap()
                .set_duration(gst::ClockTime::from_mseconds(10));
            source.push_buffer(packet)?;
        }
        let decoded = pcm
            .try_pull_sample(gst::ClockTime::from_seconds(2))
            .context("no decoded audio")?;
        ensure!(decoded.buffer().unwrap().size() > 0, "empty PCM");
        decoder.set_audio_muted(true)?;
        assert!(
            decoder
                .0
                .by_name("audio_volume")
                .unwrap()
                .property::<bool>("mute")
        );
        encoder.error()?;
        decoder.error()?;
        Ok(())
    }
}
